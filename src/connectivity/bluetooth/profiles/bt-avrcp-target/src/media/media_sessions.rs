// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, format_err};
use fidl::endpoints::{Responder, create_proxy, create_request_stream};
use fidl_fuchsia_bluetooth_avrcp as fidl_avrcp;
use fidl_fuchsia_media_sessions2::{
    DiscoveryMarker, DiscoveryProxy, SessionControlProxy, SessionInfoDelta, SessionsWatcherRequest,
    SessionsWatcherRequestStream, WatchOptions,
};
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_inspect as inspect;
use fuchsia_inspect_derive::{AttachError, Inspect};
use fuchsia_sync::RwLock;
use futures::{Future, TryStreamExt};
use log::{trace, warn};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use crate::media::inspect::MediaSessionsInspect;
use crate::media::media_state::{
    MEDIA_SESSION_ADDRESSED_PLAYER_ID, MEDIA_SESSION_DISPLAYABLE_NAME, MediaState, TrackIdGenerator,
};
use crate::media::media_types::Notification;
use crate::types::bounded_queue::BoundedQueue;
use crate::types::{MAX_NOTIFICATION_EVENT_QUEUE_SIZE, NotificationData};

/// The system-wide ID assigned to a specific MediaSession. This identifier is created and assigned
/// by the Fuchsia media system.
/// These IDs are used internally to disambiguate media sessions.
#[derive(Debug, Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct MediaSessionId(pub u64);

/// Outcome of handling a `WatchNotification` registration request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NotificationRegistration {
    /// Responder was queued, resolved immediately, or intentionally dropped without shutdown
    /// (`AddressedPlayerChanged`).
    Accepted,
    /// Responder was immediately answered with a `TargetAvcError`.
    Rejected,
}

#[derive(Debug, Clone)]
pub(crate) struct MediaSessions {
    inner: Arc<RwLock<MediaSessionsInner>>,
}

impl Inspect for &mut MediaSessions {
    fn iattach(self, parent: &inspect::Node, name: impl AsRef<str>) -> Result<(), AttachError> {
        self.inner.write().iattach(parent, name)
    }
}

/// Drop guard that marks the `SessionsWatcher` stream inactive when `watch_media_sessions`
/// returns or is cancelled.
struct WatcherActiveGuard(Arc<RwLock<MediaSessionsInner>>);

impl Drop for WatcherActiveGuard {
    fn drop(&mut self) {
        self.0.write().set_watcher_active(false);
    }
}

impl MediaSessions {
    pub fn create() -> Self {
        Self { inner: Arc::new(RwLock::new(MediaSessionsInner::new())) }
    }

    // Returns a future that watches local MediaSessions for updates.
    pub fn watch(&self) -> impl Future<Output = Result<(), anyhow::Error>> + '_ {
        // MediaSession Service Setup
        // Set up the MediaSession Discovery service. Connect to the session watcher.
        let discovery = connect_to_protocol::<DiscoveryMarker>()
            .expect("Couldn't connect to discovery service.");
        let (watcher_client, watcher_requests) = create_request_stream();

        // Subscribe to all players. The active player is the player that has sent this
        // component the most recent SessionUpdate with an active status.
        let watch_options = WatchOptions::default();

        if let Err(e) = discovery
            .watch_sessions(&watch_options, watcher_client)
            .context("Should be able to watch media sessions")
        {
            warn!("FIDL error watching sessions: {:?}", e);
        }
        // End MediaSession Service Setup

        self.watch_media_sessions(discovery, watcher_requests)
    }

    pub fn get_active_session_id(&self) -> Option<MediaSessionId> {
        self.inner.read().active_session_id
    }

    pub fn get_active_session(&self) -> Result<MediaState, Error> {
        let r_inner = self.inner.read().get_active_session();
        r_inner.ok_or_else(|| format_err!("No active player"))
    }

    pub fn get_supported_notification_events(&self) -> &'static [fidl_avrcp::NotificationEvent] {
        self.inner.read().get_supported_notification_events()
    }

    pub fn get_media_player_items(
        &self,
    ) -> Result<Vec<fidl_avrcp::MediaPlayerItem>, fidl_avrcp::TargetAvcError> {
        self.inner.read().get_media_player_items()
    }

    pub fn set_addressed_player(
        &self,
        player_id: fidl_avrcp::AddressedPlayerId,
    ) -> Result<(), fidl_avrcp::TargetAvcError> {
        self.inner.write().set_addressed_player(player_id)
    }

    pub fn update_battery_status(&self, status: fidl_avrcp::BatteryStatus) {
        self.inner.write().update_battery_status(status);
    }

    /// Registers a notification identified by the `event_id`.
    ///
    /// Returns whether the registration was accepted or immediately rejected with a
    /// `TargetAvcError`. Callers must drive a timer for [`Self::next_notification_deadline`] and
    /// invoke [`Self::update_notification_responders`] when it elapses.
    pub fn register_notification(
        &self,
        event_id: fidl_avrcp::NotificationEvent,
        current: Notification,
        pos_change_interval: u32,
        responder: fidl_avrcp::TargetHandlerWatchNotificationResponder,
    ) -> Result<NotificationRegistration, fidl::Error> {
        trace!(current:?, pos_change_interval:%; "Registering notification for {event_id:?}");
        self.inner.write().register_notification(event_id, current, pos_change_interval, responder)
    }

    /// Returns the earliest deadline among outstanding notifications when an active session exists.
    pub fn next_notification_deadline(&self) -> Option<fasync::MonotonicInstant> {
        self.inner.read().next_notification_deadline()
    }

    /// Updates outstanding notification responders for the active session.
    pub fn update_notification_responders(&self) {
        self.inner.write().update_notification_responders();
    }

    pub(crate) async fn watch_media_sessions(
        &self,
        discovery: DiscoveryProxy,
        mut watcher_requests: SessionsWatcherRequestStream,
    ) -> Result<(), anyhow::Error> {
        let sessions_inner = self.inner.clone();
        sessions_inner.write().set_watcher_active(true);
        let _watcher_guard = WatcherActiveGuard(sessions_inner.clone());
        while let Some(req) =
            watcher_requests.try_next().await.expect("Failed to serve Watcher service")
        {
            match req {
                SessionsWatcherRequest::SessionUpdated {
                    session_id: id,
                    session_info_delta: delta,
                    responder,
                } => {
                    responder.send()?;
                    trace!(id:%, delta:?; "MediaSession update");

                    // Since we are listening to all sessions, update the currently
                    // active media session id every time a watcher event is triggered and
                    // the session is locally active.
                    // If there is currently no active session, default the current session
                    // to be the active session.
                    // This means AVRCP commands will be queried/set to the player that has most
                    // recently changed to active status.
                    match (self.get_active_session_id(), delta.is_locally_active) {
                        (None, _) | (_, Some(true)) => {
                            let _ = sessions_inner
                                .write()
                                .update_target_session_id(Some(MediaSessionId(id)));
                        }
                        _ => {}
                    };

                    // If this is our first time receiving updates from this MediaPlayer, create
                    // a session control proxy and connect to the session.
                    sessions_inner.write().create_or_update_session(
                        discovery.clone(),
                        MediaSessionId(id),
                        delta,
                        &create_session_control_proxy,
                    )?;

                    trace!(state:? = sessions_inner; "MediaSession state after update");
                }
                SessionsWatcherRequest::SessionRemoved { session_id, responder } => {
                    // A media session with id `session_id` has been removed.
                    responder.send()?;

                    // Clear any outstanding notifications with a player changed response.
                    // Clear the currently active session, if it equals `session_id`.
                    // Clear entry in state map.
                    let _ = sessions_inner.write().clear_session(&MediaSessionId(session_id));
                    trace!(session_id:%, state:? = sessions_inner;
                        "Removed session from MediaSession state",
                    );
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct MediaSessionsInner {
    // The currently active MediaSession id.
    // If present, the `active_session_id` should be present in `map`.
    active_session_id: Option<MediaSessionId>,
    // The map of ids to the respective media session.
    map: HashMap<MediaSessionId, MediaState>,
    // The map of outstanding notifications.
    notifications: HashMap<fidl_avrcp::NotificationEvent, BoundedQueue<NotificationData>>,
    // Shared monotonic track ID allocator across all sessions on our virtual player.
    track_id_generator: TrackIdGenerator,
    // Inspect state for tracked sessions and notifications.
    inspect: MediaSessionsInspect,
}

impl Inspect for &mut MediaSessionsInner {
    fn iattach(self, parent: &inspect::Node, name: impl AsRef<str>) -> Result<(), AttachError> {
        self.inspect.iattach(parent, name)
    }
}

impl MediaSessionsInner {
    pub fn new() -> Self {
        Self {
            active_session_id: None,
            map: HashMap::new(),
            notifications: HashMap::new(),
            track_id_generator: TrackIdGenerator::default(),
            inspect: MediaSessionsInspect::default(),
        }
    }

    fn set_watcher_active(&mut self, active: bool) {
        self.inspect.set_watcher_active(active);
    }

    pub fn get_active_session(&self) -> Option<MediaState> {
        self.active_session_id.as_ref().and_then(|id| self.map.get(id).cloned())
    }

    pub fn get_supported_notification_events(&self) -> &'static [fidl_avrcp::NotificationEvent] {
        &[
            fidl_avrcp::NotificationEvent::AddressedPlayerChanged,
            fidl_avrcp::NotificationEvent::PlayerApplicationSettingChanged,
            fidl_avrcp::NotificationEvent::PlaybackStatusChanged,
            fidl_avrcp::NotificationEvent::TrackChanged,
            fidl_avrcp::NotificationEvent::TrackPosChanged,
            fidl_avrcp::NotificationEvent::BattStatusChanged,
        ]
    }

    /// Returns the list of supported Media Player Items.
    pub fn get_media_player_items(
        &self,
    ) -> Result<Vec<fidl_avrcp::MediaPlayerItem>, fidl_avrcp::TargetAvcError> {
        // Return a fixed singleton item as we currently only support one active media session.
        self.get_active_session().map_or(
            Err(fidl_avrcp::TargetAvcError::RejectedNoAvailablePlayers),
            |state| {
                Ok(vec![fidl_avrcp::MediaPlayerItem {
                    player_id: Some(MEDIA_SESSION_ADDRESSED_PLAYER_ID),
                    major_type: Some(fidl_avrcp::MajorPlayerType::AUDIO),
                    sub_type: Some(fidl_avrcp::PlayerSubType::empty()),
                    playback_status: Some(
                        state.session_info().get_play_status().get_playback_status(),
                    ),
                    displayable_name: Some(MEDIA_SESSION_DISPLAYABLE_NAME.to_string()),
                    ..Default::default()
                }])
            },
        )
    }

    /// Removes the tracked MediaSession specified by `id`.
    /// Returns the state associated with the removed session.
    pub fn clear_session(&mut self, id: &MediaSessionId) -> Option<MediaState> {
        if Some(id) == self.active_session_id.as_ref() {
            let _ = self.update_target_session_id(None);
        }
        self.inspect.remove_session(id);
        self.map.remove(id)
    }

    /// Clears all outstanding notifications with an AddressedPlayerChanged error.
    pub fn clear_notification_responders(&mut self) {
        for notif_data in self.notifications.drain().map(|(_, q)| q.into_iter()).flatten() {
            if let Err(e) = notif_data.update_responder(
                &fidl_avrcp::NotificationEvent::TrackChanged, // Irrelevant Event ID.
                Err(fidl_avrcp::TargetAvcError::RejectedAddressedPlayerChanged),
            ) {
                warn!("Error clearing the responder: {e:?}");
            }
        }
        self.inspect.update_outstanding_notifications(&self.notifications);
        trace!("After evicting cleared responders: {:?}", self.notifications);
    }

    /// Updates the active target session ID with the new session specified by `id`.
    /// Clear all outstanding notifications if the session has changed.
    /// Return the previous ID if the active session has changed.
    pub fn update_target_session_id(
        &mut self,
        id: Option<MediaSessionId>,
    ) -> Option<MediaSessionId> {
        // No change in the active session so we maintain any existing notifications.
        if id == self.active_session_id {
            return None;
        }

        self.clear_notification_responders();
        let prev = std::mem::replace(&mut self.active_session_id, id);
        self.inspect.record_active_session_id(self.active_session_id);
        prev
    }

    /// Returns the earliest deadline among outstanding notifications when an active session exists.
    ///
    /// `NotificationData::notification_value_changed` checks `expected_response_time` only for
    /// `TrackPosChanged`, so other events must keep it `None` to avoid spinning the caller loop.
    pub fn next_notification_deadline(&self) -> Option<fasync::MonotonicInstant> {
        if !self.active_session_id.as_ref().is_some_and(|id| self.map.contains_key(id)) {
            return None;
        }
        self.notifications
            .values()
            .flat_map(BoundedQueue::iter)
            .filter_map(NotificationData::expected_response_time)
            .min()
    }

    /// Update outstanding notification responders for the active session.
    pub fn update_notification_responders(&mut self) {
        let Some(state) = self.get_active_session() else { return };
        let curr_value: Notification = state.session_info().into();

        self.notifications = self
            .notifications
            .drain()
            .map(|(event_id, queue)| {
                (
                    event_id,
                    queue
                        .into_iter()
                        .filter_map(|notif_data| {
                            notif_data
                                .update_responder(&event_id, Ok(curr_value.clone()))
                                .unwrap_or(None)
                        })
                        .collect(),
                )
            })
            .collect();

        self.inspect.update_outstanding_notifications(&self.notifications);
        trace!("Notifications after evicting updated responders: {:?}", self.notifications);
    }

    /// Applies a MediaSession update `delta` for the provided session `id`.
    pub fn create_or_update_session<F>(
        &mut self,
        discovery: DiscoveryProxy,
        id: MediaSessionId,
        delta: SessionInfoDelta,
        create_fn: F,
    ) -> Result<(), Error>
    where
        F: Fn(DiscoveryProxy, MediaSessionId) -> Result<SessionControlProxy, Error>,
    {
        let track_id_generator = &mut self.track_id_generator;
        let state = match self.map.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(MediaState::new(create_fn(discovery, id)?)),
        };
        state.update_session_info(delta, track_id_generator);
        self.inspect.record_session_update(id, state.session_info_ref());

        // Update any outstanding notification responders with the change in state.
        self.update_notification_responders();
        Ok(())
    }

    /// Registers a notification watcher for the provided `event_id`.
    /// Returns [`NotificationRegistration::Accepted`] if the request was queued, resolved, or
    /// intentionally dropped, or [`NotificationRegistration::Rejected`] if it was answered
    /// immediately with an error.
    pub fn register_notification(
        &mut self,
        event_id: fidl_avrcp::NotificationEvent,
        current: Notification,
        pos_change_interval: u32,
        responder: fidl_avrcp::TargetHandlerWatchNotificationResponder,
    ) -> Result<NotificationRegistration, fidl::Error> {
        // If the `event_id` is not supported, reject the registration.
        if !self.get_supported_notification_events().contains(&event_id) {
            responder.send(Err(fidl_avrcp::TargetAvcError::RejectedInvalidParameter))?;
            return Ok(NotificationRegistration::Rejected);
        }

        // If there is no current media session, reject the registration.
        //
        // For the TrackPosChanged event id, ignore the input parameter `current`
        // and use current local values.
        // The response timeout (nanos) will be the scaled (nonzero) `pos_change_interval`
        // duration after the current time.
        //
        // For AddressedPlayerChanged, hang indefinitely because we currently only
        // support one player and our ID will not change.
        //
        // For all other event_ids, use the provided `current` parameter, and the `response_timeout`
        // is not needed.
        let Some(active_session) = self.get_active_session() else {
            responder.send(Err(fidl_avrcp::TargetAvcError::RejectedNoAvailablePlayers))?;
            return Ok(NotificationRegistration::Rejected);
        };
        let (current_values, response_timeout) = match (event_id, pos_change_interval) {
            (fidl_avrcp::NotificationEvent::TrackPosChanged, 0) => {
                responder.send(Err(fidl_avrcp::TargetAvcError::RejectedInvalidParameter))?;
                return Ok(NotificationRegistration::Rejected);
            }
            (fidl_avrcp::NotificationEvent::TrackPosChanged, interval) => {
                let current_values = active_session.session_info().into();
                let response_timeout =
                    active_session.session_info().get_playback_rate().map_or(None, |r| {
                        r.reference_deadline(zx::MonotonicDuration::from_seconds(interval as i64))
                    });
                (current_values, response_timeout)
            }
            (fidl_avrcp::NotificationEvent::AddressedPlayerChanged, _) => {
                responder.drop_without_shutdown();
                return Ok(NotificationRegistration::Accepted);
            }
            (_, _) => (current, None),
        };

        // Given the response timeout (nanos), the deadline is the `response_timeout`
        // amount of time after now.
        let response_deadline = response_timeout.map(|t| fasync::MonotonicInstant::after(t));

        let data = NotificationData::new(
            event_id,
            current_values,
            pos_change_interval,
            response_deadline,
            responder,
        );

        let _evicted = self
            .notifications
            .entry(event_id)
            .or_insert_with(|| BoundedQueue::new(MAX_NOTIFICATION_EVENT_QUEUE_SIZE))
            .insert(data);

        // Notify the evicted responder that the TG has removed it from the active list of responders.
        // Reply with the current value of the notification.
        // This will happen automatically, when `_evicted` is dropped.

        // Update outstanding responders with potentially new session data.
        self.update_notification_responders();

        Ok(NotificationRegistration::Accepted)
    }

    /// Sets the active addressed player to the provided `player_id`.
    ///
    /// Returns `RejectedNoAvailablePlayers` if there is no active session.
    /// Returns `RejectedInvalidPlayerId` if the provided `player_id` does not match the fixed
    /// `MEDIA_SESSION_ADDRESSED_PLAYER_ID` as this implementation currently only supports one
    /// player.
    fn set_addressed_player(
        &self,
        player_id: fidl_avrcp::AddressedPlayerId,
    ) -> Result<(), fidl_avrcp::TargetAvcError> {
        self.get_active_session().map_or(
            Err(fidl_avrcp::TargetAvcError::RejectedNoAvailablePlayers),
            |_| {
                if player_id.id == MEDIA_SESSION_ADDRESSED_PLAYER_ID {
                    Ok(())
                } else {
                    Err(fidl_avrcp::TargetAvcError::RejectedInvalidPlayerId)
                }
            },
        )
    }

    /// Updates all sessions with the Fuchsia-local battery `status`.
    fn update_battery_status(&mut self, status: fidl_avrcp::BatteryStatus) {
        for (session_id, state) in self.map.iter_mut() {
            state.update_battery_status(status);
            self.inspect.record_battery_status(session_id, status);
        }

        // Update any outstanding notification responders for the active session as the battery
        // status may have changed.
        self.update_notification_responders();
    }
}

/// Creates a session control proxy from the Discovery protocol and connects to the session
/// specified by `id`.
fn create_session_control_proxy(
    discovery: DiscoveryProxy,
    id: MediaSessionId,
) -> Result<SessionControlProxy, Error> {
    let (session_proxy, session_request_stream) = create_proxy();
    discovery.connect_to_session(id.0, session_request_stream)?;
    Ok(session_proxy)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::media::media_state::tests::{
        create_metadata, create_metadata_title, create_player_status,
    };
    use crate::media::media_types::ValidPlayStatus;
    use crate::tests::generate_empty_watch_notification;

    use assert_matches::assert_matches;
    use core::task::Poll;
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_bluetooth_avrcp::{NotificationEvent, TargetHandlerMarker};
    use fidl_fuchsia_media as fidl_media_types;
    use fidl_fuchsia_media_sessions2 as fidl_media;
    use fuchsia_inspect::Inspector;
    use fuchsia_inspect_derive::WithInspect;
    use futures::FutureExt;
    use futures::future::join_all;
    use std::cell::Cell;
    use std::pin::pin;

    /// Creates the MediaSessions object and sets an active session if `is_active` = true.
    /// Returns the object and the id of the set active session.
    fn create_session(
        discovery: DiscoveryProxy,
        id: MediaSessionId,
        is_active: bool,
    ) -> MediaSessionsInner {
        let mut sessions = MediaSessionsInner::new();

        if is_active {
            sessions.active_session_id = Some(id.clone());
        }
        let create_res = sessions.create_or_update_session(
            discovery.clone(),
            id,
            SessionInfoDelta::default(),
            &create_session_control_proxy,
        );
        assert_matches!(create_res, Ok(_));

        sessions
    }

    #[fuchsia::test]
    /// Normal case of registering a supported notification.
    /// Notification should be packaged into a `NotificationData` and inserted
    /// into the HashMap.
    /// Since there are no state updates, it should stay there until the variable goes
    /// out of program scope.
    async fn test_register_notification_supported() {
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let disc_clone = discovery.clone();

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");

        {
            let supported_id = NotificationEvent::TrackChanged;
            // Create an active session.
            let id = MediaSessionId(1234);
            let mut inner = create_session(disc_clone.clone(), id, true);

            let current =
                fidl_avrcp::Notification { track_id: Some(u64::MAX), ..Default::default() };
            let res = inner.register_notification(supported_id, current.into(), 0, responder);
            assert_matches!(res, Ok(NotificationRegistration::Accepted));
            assert_single_notification_without_deadline(&inner, supported_id);
        }

        // Drop is impl'd for NotificationData, so when `inner` is dropped when
        // `handle_n_watch_notifications` returns, the current value will be returned.
        let result = result_fut.await.expect("notification response");
        assert_eq!(
            result,
            Ok(fidl_avrcp::Notification { track_id: Some(u64::MAX), ..Default::default() })
        );
    }

    #[fuchsia::test]
    /// Test the insertion of a TrackPosChanged notification while playback is stopped.
    /// It should be queued without a response deadline.
    async fn test_register_notification_track_pos_changed() {
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let disc_clone = discovery.clone();

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");

        {
            // Create an active session.
            let id = MediaSessionId(1234);
            let mut inner = create_session(disc_clone.clone(), id, true);

            // Because this is TrackPosChanged, the given `current` data should be ignored.
            let ignored_current =
                fidl_avrcp::Notification { pos: Some(1234), ..Default::default() };
            let supported_id = NotificationEvent::TrackPosChanged;
            // Register the TrackPosChanged with an interval of 2 seconds.
            let res =
                inner.register_notification(supported_id, ignored_current.into(), 2, responder);
            // Even though we provide a pos_change_interval of 2, playback is currently stopped,
            // so there is no response deadline on the queued notification.
            assert_matches!(res, Ok(NotificationRegistration::Accepted));
            assert_single_notification_without_deadline(&inner, supported_id);
        }

        // `watch_notification` should return the current value stored because no
        // state has changed.
        let result = result_fut.await.expect("notification response");
        assert_eq!(
            result,
            Ok(fidl_avrcp::Notification { pos: Some(u32::MAX), ..Default::default() }),
        );
    }

    fn assert_single_notification_without_deadline(
        inner: &MediaSessionsInner,
        event_id: NotificationEvent,
    ) {
        let queue = inner
            .notifications
            .get(&event_id)
            .expect("Notification should be registered for this ID");
        assert_eq!(1, queue.len());
        assert_eq!(None, queue.iter().next().expect("entry exists").expected_response_time());
        assert_eq!(None, inner.next_notification_deadline());
    }

    fn register_track_pos(
        exec: &mut fasync::TestExecutor,
        sessions: &MediaSessions,
        proxy: &mut fidl_avrcp::TargetHandlerProxy,
        stream: &mut fidl_avrcp::TargetHandlerRequestStream,
        interval: u32,
    ) -> fidl::client::QueryResponseFut<fidl_avrcp::TargetHandlerWatchNotificationResult> {
        let Poll::Ready(Ok((result_fut, responder))) =
            exec.run_until_stalled(&mut pin!(generate_empty_watch_notification(proxy, stream)))
        else {
            panic!("expected ready watch notification");
        };
        assert_matches!(
            sessions.register_notification(
                NotificationEvent::TrackPosChanged,
                fidl_avrcp::Notification::default().into(),
                interval,
                responder,
            ),
            Ok(NotificationRegistration::Accepted)
        );
        result_fut
    }

    fn create_playing_sessions(discovery: DiscoveryProxy, id: MediaSessionId) -> MediaSessions {
        let sessions = MediaSessions::create();
        {
            let mut inner = sessions.inner.write();
            let _ = inner.update_target_session_id(Some(id));
            let delta = fidl_media::SessionInfoDelta {
                player_status: Some(create_player_status()),
                ..Default::default()
            };
            assert_matches!(
                inner.create_or_update_session(discovery, id, delta, &create_session_control_proxy),
                Ok(())
            );
        }
        sessions
    }

    #[fuchsia::test]
    fn test_next_notification_deadline() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let mut now = fasync::MonotonicInstant::from_nanos(555_555_555);
        exec.set_fake_time(now);

        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        assert_eq!(None, MediaSessions::create().next_notification_deadline());

        let id = MediaSessionId(1234);
        let sessions = create_playing_sessions(discovery.clone(), id);
        let max_interval = zx::MonotonicDuration::from_seconds(i64::from(u32::MAX));
        assert_eq!(None, sessions.next_notification_deadline());

        // Returns the earliest deadline without spawning tasks or registering timers.
        let mut long_fut =
            register_track_pos(&mut exec, &sessions, &mut proxy, &mut stream, u32::MAX);
        assert_eq!(sessions.next_notification_deadline(), Some(now + max_interval));
        let mut short_fut = register_track_pos(&mut exec, &sessions, &mut proxy, &mut stream, 10);
        assert_eq!(
            sessions.next_notification_deadline(),
            Some(now + zx::MonotonicDuration::from_seconds(10))
        );
        assert_eq!(1, Arc::strong_count(&sessions.inner));
        assert_eq!(0, Arc::weak_count(&sessions.inner));
        assert_eq!(None, fasync::TestExecutor::next_timer());

        // Resolving via position advance clears the deadline.
        now += zx::MonotonicDuration::from_millis(1);
        exec.set_fake_time(now);
        sessions.update_notification_responders();
        assert_matches!(exec.run_until_stalled(&mut long_fut), Poll::Ready(Ok(Ok(_))));
        assert_matches!(exec.run_until_stalled(&mut short_fut), Poll::Ready(Ok(Ok(_))));
        assert_eq!(None, sessions.next_notification_deadline());

        // Evicting the earliest entry advances the deadline to the remaining queue entries.
        let mut evicted_fut = register_track_pos(&mut exec, &sessions, &mut proxy, &mut stream, 10);
        let mut queued_futs: Vec<_> = (0..MAX_NOTIFICATION_EVENT_QUEUE_SIZE)
            .map(|_| register_track_pos(&mut exec, &sessions, &mut proxy, &mut stream, u32::MAX))
            .collect();
        assert_matches!(exec.run_until_stalled(&mut evicted_fut), Poll::Ready(Ok(Ok(_))));
        assert_eq!(sessions.next_notification_deadline(), Some(now + max_interval));

        // Clearing notifications on an active session change clears the deadline.
        let _ = sessions.inner.write().update_target_session_id(Some(MediaSessionId(5678)));
        for fut in &mut queued_futs {
            assert_matches!(
                exec.run_until_stalled(fut),
                Poll::Ready(Ok(Err(fidl_avrcp::TargetAvcError::RejectedAddressedPlayerChanged)))
            );
        }
        assert_eq!(None, sessions.next_notification_deadline());

        // A zero-deadline registration resolves immediately and leaves no deadline queued.
        let _ = sessions.inner.write().update_target_session_id(Some(id));
        let fast_delta = fidl_media::SessionInfoDelta {
            player_status: Some(fidl_media::PlayerStatus {
                player_state: Some(fidl_media::PlayerState::Playing),
                timeline_function: Some(fidl_media_types::TimelineFunction {
                    subject_time: 0,
                    reference_time: now.into_nanos(),
                    subject_delta: u32::MAX,
                    reference_delta: 1,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_matches!(
            sessions.inner.write().create_or_update_session(
                discovery,
                id,
                fast_delta,
                &create_session_control_proxy,
            ),
            Ok(())
        );
        let mut immediate_fut =
            register_track_pos(&mut exec, &sessions, &mut proxy, &mut stream, 1);
        assert_eq!(1, Arc::strong_count(&sessions.inner));
        assert_eq!(0, Arc::weak_count(&sessions.inner));
        assert_eq!(None, fasync::TestExecutor::next_timer());
        assert_matches!(exec.run_until_stalled(&mut immediate_fut), Poll::Ready(Ok(Ok(_))));
        assert_eq!(None, sessions.next_notification_deadline());

        // Returns `None` if `active_session_id` has no entry in `map` while a notification remains.
        let mut orphan_fut =
            register_track_pos(&mut exec, &sessions, &mut proxy, &mut stream, u32::MAX);
        assert!(sessions.next_notification_deadline().is_some());
        let _ = sessions.inner.write().map.remove(&id);
        assert_eq!(None, sessions.next_notification_deadline());
        drop(sessions);
        assert_matches!(exec.run_until_stalled(&mut orphan_fut), Poll::Ready(Ok(Ok(_))));
    }

    #[fuchsia::test]
    /// Test the insertion of a AddressedPlayerChanged notification.
    /// It should not resolve.
    async fn test_register_notification_addressed_player_changed() {
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let disc_clone = discovery.clone();

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");

        // Create an active session.
        let id = MediaSessionId(1234);
        let mut inner = create_session(disc_clone.clone(), id, true);

        let supported_id = NotificationEvent::AddressedPlayerChanged;
        let res = inner.register_notification(
            supported_id,
            fidl_avrcp::Notification::default().into(),
            2,
            responder,
        );
        assert_matches!(res, Ok(NotificationRegistration::Accepted));
        assert!(!inner.notifications.contains_key(&supported_id));

        // Should not be resolved.
        assert!(result_fut.now_or_never().is_none());
    }

    #[fuchsia::test]
    /// Test the insertion of a supported notification, but no active session.
    /// Upon insertion, the supported notification should be rejected and sent over
    /// the responder.
    async fn test_register_notification_no_active_session() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");

        {
            // Create state with no active session.
            let mut inner = MediaSessionsInner::new();

            let current = fidl_avrcp::Notification::default();
            let event_id = NotificationEvent::PlaybackStatusChanged;
            let res = inner.register_notification(event_id, current.into(), 0, responder);
            assert_matches!(res, Ok(NotificationRegistration::Rejected));
        }

        assert_matches!(
            result_fut.await.expect("Fidl call should work"),
            Err(fidl_avrcp::TargetAvcError::RejectedNoAvailablePlayers)
        );
    }

    #[fuchsia::test]
    /// Test the insertion of an unsupported notification.
    /// Upon insertion, the unsupported notification should be rejected, and the responder
    /// should immediately be called with a `RejectedInvalidParameter`.
    async fn test_register_notification_unsupported() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");

        {
            let mut inner = MediaSessionsInner::new();
            let unsupported_id = NotificationEvent::SystemStatusChanged;
            let current = fidl_avrcp::Notification::default();
            let res = inner.register_notification(unsupported_id, current.into(), 0, responder);
            assert_matches!(res, Ok(NotificationRegistration::Rejected));
        }

        assert_matches!(
            result_fut.await.expect("Fidl call should work"),
            Err(fidl_avrcp::TargetAvcError::RejectedInvalidParameter)
        );
    }

    #[fuchsia::test]
    /// 1. Test insertion of a new MediaSession update into the map. Creates a control
    /// proxy, and inserts into the state map. No outstanding notifications so no updates.
    /// 2. Test updating of an existing MediaSession in the map. The SessionInfo should change.
    async fn test_create_and_update_media_session() {
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();

        let id = MediaSessionId(1234);
        let mut sessions = create_session(discovery.clone(), id, true);
        assert!(sessions.map.contains_key(&id));

        let new_delta = fidl_media::SessionInfoDelta {
            player_status: Some(fidl_media::PlayerStatus {
                shuffle_on: Some(true),
                player_state: Some(fidl_media::PlayerState::Playing),
                ..Default::default()
            }),
            ..Default::default()
        };
        let update_res = sessions.create_or_update_session(
            discovery.clone(),
            id.clone(),
            new_delta,
            &create_session_control_proxy,
        );
        assert_matches!(update_res, Ok(_));
        assert!(sessions.map.contains_key(&id));

        let new_state = sessions
            .map
            .get(&id)
            .expect("There should be an existing session with id = `id`")
            .clone();
        assert_eq!(
            ValidPlayStatus::new(None, None, Some(fidl_avrcp::PlaybackStatus::Playing)),
            new_state.session_info().get_play_status().clone()
        );
    }

    #[fuchsia::test]
    async fn create_or_update_session_calls_create_fn_once_per_session() {
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let mut sessions = MediaSessionsInner::new();
        let create_calls = Cell::new(0usize);
        let create_fn = |disc, session_id| {
            create_calls.set(create_calls.get() + 1);
            create_session_control_proxy(disc, session_id)
        };

        let id = MediaSessionId(1234);
        assert_matches!(
            sessions.create_or_update_session(
                discovery.clone(),
                id,
                SessionInfoDelta::default(),
                &create_fn,
            ),
            Ok(())
        );
        assert_eq!(create_calls.get(), 1);

        // Subsequent updates to the same session should not call `create_fn` again,
        // while still applying the updated session state.
        let update_delta = fidl_media::SessionInfoDelta {
            player_status: Some(fidl_media::PlayerStatus {
                player_state: Some(fidl_media::PlayerState::Playing),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_matches!(
            sessions.create_or_update_session(discovery.clone(), id, update_delta, &create_fn),
            Ok(())
        );
        assert_eq!(create_calls.get(), 1);
        assert_eq!(
            sessions.map.get(&id).expect("session should exist").session_info().get_play_status(),
            ValidPlayStatus::new(None, None, Some(fidl_avrcp::PlaybackStatus::Playing))
        );

        // Creating a different session or recreating a cleared session calls `create_fn` again.
        let other_id = MediaSessionId(5678);
        assert_matches!(
            sessions.create_or_update_session(
                discovery.clone(),
                other_id,
                SessionInfoDelta::default(),
                &create_fn,
            ),
            Ok(())
        );
        assert_eq!(create_calls.get(), 2);

        let _ = sessions.clear_session(&id);
        assert_matches!(
            sessions.create_or_update_session(
                discovery,
                id,
                SessionInfoDelta::default(),
                &create_fn,
            ),
            Ok(())
        );
        assert_eq!(create_calls.get(), 3);
    }

    #[fuchsia::test]
    /// Tests updating the active session_id correctly changes the currently
    /// playing active media session, as well as clears any outstanding notifications.
    /// 1. Test updating active_session_id with the same id does nothing.
    /// 2. Test updating active_session_id with a new id updates active id.
    async fn update_target_session_id() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();

        // Create a new active session with default state.
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let id = MediaSessionId(1234);
        let mut sessions = create_session(discovery.clone(), id, true);

        // 1. Update with the same id.
        let no_update = sessions.update_target_session_id(Some(id));
        assert_eq!(None, no_update);

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");
        {
            let supported_id = NotificationEvent::TrackChanged;
            let current =
                fidl_avrcp::Notification { track_id: Some(u64::MAX), ..Default::default() };
            let res = sessions.register_notification(supported_id, current.into(), 0, responder);
            assert_matches!(res, Ok(NotificationRegistration::Accepted));
            assert_eq!(
                1,
                sessions
                    .notifications
                    .get(&supported_id)
                    .expect("The notification should be registered")
                    .len()
            );

            // 2. Update with a new id.
            let new_id = MediaSessionId(9876);
            let expected_old_id = Some(id);
            let evicted_id = sessions.update_target_session_id(Some(new_id));
            assert_eq!(expected_old_id, evicted_id);
            assert_eq!(false, sessions.notifications.contains_key(&supported_id));
        }

        // The result of this should be a AddressedPlayerChanged, since we updated
        // the active session id amidst an outstanding notification.
        assert_matches!(
            result_fut.await.expect("Fidl call should work"),
            Err(fidl_avrcp::TargetAvcError::RejectedAddressedPlayerChanged)
        );
    }

    #[fuchsia::test]
    /// Tests that updating any outstanding responders behaves as expected.
    /// 1. Makes n calls to `watch_notification` to create n responders.
    /// 2. Inserts these responders into the map.
    /// 3. Mocks an update from MediaSession that changes internal state.
    /// 4. Updates all responders.
    /// 5. Ensures the resolved responders return the correct updated current notification
    /// values.
    async fn test_update_notification_responders() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();

        // Create a new active session with default state.
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let id = MediaSessionId(1234);
        let mut sessions = create_session(discovery, id, true);

        // Create n WatchNotification responders.
        let requested_event_ids = vec![
            NotificationEvent::PlayerApplicationSettingChanged,
            NotificationEvent::PlaybackStatusChanged,
            NotificationEvent::TrackChanged,
            NotificationEvent::TrackPosChanged,
            NotificationEvent::BattStatusChanged,
        ];
        let n: usize = requested_event_ids.len();
        let mut responders = vec![];
        let mut proxied_futs = vec![];

        for _ in 0..n {
            let (result_fut, responder) =
                generate_empty_watch_notification(&mut proxy, &mut stream)
                    .await
                    .expect("valid request");

            responders.push(responder);
            proxied_futs.push(result_fut);
        }

        {
            let ids = requested_event_ids.clone();
            for (event_id, responder) in ids.into_iter().zip(responders.into_iter()) {
                let current_val = match event_id {
                    NotificationEvent::TrackChanged => {
                        fidl_avrcp::Notification { track_id: Some(u64::MAX), ..Default::default() }
                    }
                    NotificationEvent::PlaybackStatusChanged => fidl_avrcp::Notification {
                        status: Some(fidl_avrcp::PlaybackStatus::Stopped),
                        ..Default::default()
                    },
                    NotificationEvent::PlayerApplicationSettingChanged => {
                        fidl_avrcp::Notification {
                            application_settings: Some(fidl_avrcp::PlayerApplicationSettings {
                                shuffle_mode: Some(fidl_avrcp::ShuffleMode::Off),
                                repeat_status_mode: Some(fidl_avrcp::RepeatStatusMode::Off),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }
                    }
                    NotificationEvent::TrackPosChanged => {
                        fidl_avrcp::Notification { pos: Some(u32::MAX), ..Default::default() }
                    }
                    NotificationEvent::BattStatusChanged => fidl_avrcp::Notification {
                        battery_status: Some(fidl_avrcp::BatteryStatus::Normal),
                        ..Default::default()
                    },
                    _ => fidl_avrcp::Notification::default(),
                };
                // Register the notification event with responder.
                let res =
                    sessions.register_notification(event_id, current_val.into(), 10, responder);
                // None of the notifications in `requested_event_ids` requires a response deadline.
                assert_matches!(res, Ok(NotificationRegistration::Accepted));
                // The notification should be registered and there should only be one of each - no
                // duplicates provided in `requested_event_ids`.
                assert_single_notification_without_deadline(&sessions, event_id);
            }
        }
        let delta = fidl_media::SessionInfoDelta {
            player_status: Some(create_player_status()),
            metadata: Some(create_metadata()),
            ..Default::default()
        };
        let new_battery_status = fidl_avrcp::BatteryStatus::FullCharge;

        // Update the local media state with session and battery changes.
        {
            let state = sessions.map.get_mut(&id).expect("active session for id exists");
            state.update_session_info(delta, &mut sessions.track_id_generator);
            state.update_battery_status(new_battery_status);
        }

        // Update all outstanding notifications.
        sessions.update_notification_responders();

        // All `n` notification requests should receive responses as the local session state has
        // changed with new values.
        let n_result_futs = join_all(proxied_futs).await;

        let track_changed_notification_current =
            fidl_avrcp::Notification { track_id: Some(1), ..Default::default() };

        let expected_responses: Vec<(NotificationEvent, fidl_avrcp::Notification)> =
            requested_event_ids
                .into_iter()
                .zip(
                    vec![
                        fidl_avrcp::Notification {
                            application_settings: Some(fidl_avrcp::PlayerApplicationSettings {
                                shuffle_mode: Some(fidl_avrcp::ShuffleMode::AllTrackShuffle),
                                repeat_status_mode: Some(fidl_avrcp::RepeatStatusMode::Off),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        fidl_avrcp::Notification {
                            status: Some(fidl_avrcp::PlaybackStatus::Playing),
                            ..Default::default()
                        },
                        track_changed_notification_current.clone(),
                        fidl_avrcp::Notification { pos: Some(0), ..Default::default() }, // Ignored
                        fidl_avrcp::Notification {
                            battery_status: Some(new_battery_status),
                            ..Default::default()
                        },
                    ]
                    .into_iter(),
                )
                .collect();

        let actual_responses: Vec<fidl_avrcp::Notification> = n_result_futs
            .into_iter()
            .map(|e1| e1.expect("FIDL call should work").expect("valid notification"))
            .collect();

        for (actual, (expected_id, expected)) in
            actual_responses.into_iter().zip(expected_responses.into_iter())
        {
            if expected_id == NotificationEvent::TrackPosChanged {
                // Since we aren't using fake time, just ensure the TrackPosChanged result exists.
                assert!(actual.pos.is_some());
            } else {
                assert_eq!(actual, expected);
            }
        }

        // Update the media information again, and verify TrackChanged returns the next track_id.
        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");
        let res = sessions.register_notification(
            NotificationEvent::TrackChanged,
            track_changed_notification_current.into(),
            0,
            responder,
        );
        // No response deadline for TrackChanged.
        assert_matches!(res, Ok(NotificationRegistration::Accepted));
        assert_single_notification_without_deadline(&sessions, NotificationEvent::TrackChanged);

        let delta = fidl_media::SessionInfoDelta {
            metadata: Some(create_metadata_title("Hello".to_string())),
            ..Default::default()
        };

        // Update the local media state with session changes.
        {
            let state = sessions.map.get_mut(&id).expect("active session for id exists");
            state.update_session_info(delta, &mut sessions.track_id_generator);
        }

        // Update all outstanding notifications.
        sessions.update_notification_responders();

        let result =
            result_fut.await.expect("FIDL call should have returned").expect("valid notification");
        let expected_next_track =
            fidl_avrcp::Notification { track_id: Some(2), ..Default::default() };
        assert_eq!(expected_next_track, result);
    }

    #[fuchsia::test]
    async fn test_register_track_changed_with_stale_track_id_resolves_immediately() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let id = MediaSessionId(1234);
        let mut sessions = create_session(discovery, id, true);

        // Advance active session through two tracks before WatchNotification arrives.
        {
            let state = sessions.map.get_mut(&id).expect("active session for id exists");
            state.update_session_info(
                fidl_media::SessionInfoDelta {
                    metadata: Some(create_metadata_title("Track 1".to_string())),
                    ..Default::default()
                },
                &mut sessions.track_id_generator,
            );
            state.update_session_info(
                fidl_media::SessionInfoDelta {
                    metadata: Some(create_metadata_title("Track 2".to_string())),
                    ..Default::default()
                },
                &mut sessions.track_id_generator,
            );
        }

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");
        let stale_current = fidl_avrcp::Notification { track_id: Some(1), ..Default::default() };
        let res = sessions.register_notification(
            NotificationEvent::TrackChanged,
            stale_current.into(),
            0,
            responder,
        );
        assert_matches!(res, Ok(NotificationRegistration::Accepted));

        let result =
            result_fut.await.expect("FIDL call should have returned").expect("valid notification");
        assert_eq!(fidl_avrcp::Notification { track_id: Some(2), ..Default::default() }, result);
    }

    #[fuchsia::test]
    async fn test_session_switch_assigns_distinct_track_ids_and_resolves_watch_notification() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let session1_id = MediaSessionId(1);
        let session2_id = MediaSessionId(2);
        let mut sessions = create_session(discovery.clone(), session1_id, true);

        // Session 1 plays its first track (gets track_id = 1).
        sessions
            .create_or_update_session(
                discovery.clone(),
                session1_id,
                fidl_media::SessionInfoDelta {
                    metadata: Some(create_metadata_title("Session 1 Song".to_string())),
                    ..Default::default()
                },
                &create_session_control_proxy,
            )
            .expect("update session 1");
        assert_eq!(sessions.get_active_session().expect("active").session_info().track_id(), 1);

        // Before WatchNotification arrives, Session 2 becomes active with its own first track.
        let _ = sessions.update_target_session_id(Some(session2_id));
        sessions
            .create_or_update_session(
                discovery,
                session2_id,
                fidl_media::SessionInfoDelta {
                    metadata: Some(create_metadata_title("Session 2 Song".to_string())),
                    ..Default::default()
                },
                &create_session_control_proxy,
            )
            .expect("update session 2");
        assert_eq!(sessions.get_active_session().expect("active").session_info().track_id(), 2);

        // WatchNotification arriving with Session 1's track_id (1) resolves immediately with 2.
        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");
        let res = sessions.register_notification(
            NotificationEvent::TrackChanged,
            fidl_avrcp::Notification { track_id: Some(1), ..Default::default() }.into(),
            0,
            responder,
        );
        assert_matches!(res, Ok(NotificationRegistration::Accepted));

        let result =
            result_fut.await.expect("FIDL call should have returned").expect("valid notification");
        assert_eq!(fidl_avrcp::Notification { track_id: Some(2), ..Default::default() }, result);
    }

    #[fuchsia::test]
    async fn test_notification_update_with_unchanged_value_is_no_op() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();

        // Create a new active session with default state.
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let id = MediaSessionId(14);
        let mut sessions = create_session(discovery, id, true);

        let (result_fut, responder) = generate_empty_watch_notification(&mut proxy, &mut stream)
            .await
            .expect("valid request");

        let event_id = NotificationEvent::BattStatusChanged;
        let current_battery_status = fidl_avrcp::BatteryStatus::Critical;
        // Initialize the session state with an arbitrary battery level.
        {
            let state = sessions.map.get_mut(&id).expect("active session for id exists");
            state.update_battery_status(current_battery_status);
        }

        let current_val = fidl_avrcp::Notification {
            battery_status: Some(current_battery_status),
            ..Default::default()
        };
        // Register the notification event with responder.
        let res = sessions.register_notification(event_id, current_val.into(), 10, responder);
        // Shouldn't require a response deadline.
        assert_matches!(res, Ok(NotificationRegistration::Accepted));
        // The notification should be registered without a deadline.
        assert_single_notification_without_deadline(&sessions, event_id);

        // Updating the current state with the same battery status should not result in a
        // notification response.
        {
            let state = sessions.map.get_mut(&id).expect("active session for id exists");
            state.update_battery_status(current_battery_status);
        }
        sessions.update_notification_responders();

        assert_matches!(futures::poll!(result_fut), Poll::Pending);
        // The notification should still be registered.
        assert_eq!(1, sessions.notifications.get(&event_id).expect("Exists in map").len());
    }

    #[fuchsia::test]
    /// Tests `clear_notification_responders` correctly sends AddressedPlayerChanged
    /// error to all outstanding notifications.
    async fn test_clear_notification_responders() {
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();

        // Create a new active session with default state.
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let id = MediaSessionId(1234);
        let mut sessions = create_session(discovery, id, true);

        // Create `n` WatchNotification responders.
        let n: usize = 4;
        let mut responders = vec![];
        let mut proxied_futs = vec![];

        for _ in 0..n {
            let (result_fut, responder) =
                generate_empty_watch_notification(&mut proxy, &mut stream)
                    .await
                    .expect("valid request");

            responders.push(responder);
            proxied_futs.push(result_fut);
        }

        {
            let supported_event_ids = vec![
                NotificationEvent::TrackChanged,
                NotificationEvent::PlayerApplicationSettingChanged,
                NotificationEvent::PlayerApplicationSettingChanged,
                NotificationEvent::BattStatusChanged,
            ];
            // How many notifications we expect in the queue for entry at key = `event_id`.
            let expected_notification_queue_sizes = vec![1, 1, 2, 1];
            for (event_id, (responder, exp_size)) in supported_event_ids
                .into_iter()
                .zip(responders.into_iter().zip(expected_notification_queue_sizes.into_iter()))
            {
                let current_val = match event_id {
                    NotificationEvent::TrackChanged => {
                        fidl_avrcp::Notification { track_id: Some(u64::MAX), ..Default::default() }
                    }
                    NotificationEvent::PlayerApplicationSettingChanged => {
                        fidl_avrcp::Notification {
                            application_settings: Some(fidl_avrcp::PlayerApplicationSettings {
                                shuffle_mode: Some(fidl_avrcp::ShuffleMode::Off),
                                repeat_status_mode: Some(fidl_avrcp::RepeatStatusMode::Off),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }
                    }
                    NotificationEvent::BattStatusChanged => fidl_avrcp::Notification {
                        battery_status: Some(fidl_avrcp::BatteryStatus::Normal),
                        ..Default::default()
                    },
                    _ => fidl_avrcp::Notification::default(),
                };
                // Register the notification event with responder.
                let res =
                    sessions.register_notification(event_id, current_val.into(), 0, responder);
                assert_matches!(res, Ok(NotificationRegistration::Accepted));
                assert_eq!(
                    exp_size,
                    sessions
                        .notifications
                        .get(&event_id)
                        .expect("The outstanding notification should be in the map")
                        .len()
                );
            }

            // Clear all outstanding notifications.
            sessions.clear_notification_responders();
            assert!(sessions.notifications.is_empty());
        }

        // Should have a response on all 'n' watch calls.
        let n_result_futs = join_all(proxied_futs).await;

        // All of these should resolve to AddressedPlayerChanged since we are clearing
        // the outstanding notification queue.
        for r in n_result_futs {
            assert_matches!(
                r.expect("Fidl call should work"),
                Err(fidl_avrcp::TargetAvcError::RejectedAddressedPlayerChanged)
            );
        }
    }

    #[fuchsia::test]
    /// 1. Test clearing a session that doesn't exist in the map does nothing.
    /// 2. Test clearing an existing session that isn't active only removes session from map.
    /// 3. Test clearing an existing and active session updates `active_session_id` and
    /// removes from map.
    async fn test_clear_session() {
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();

        // Create a new active session with default state.
        let id = MediaSessionId(1234);
        let mut sessions = create_session(discovery.clone(), id, true);
        assert!(sessions.map.contains_key(&id));

        let id2 = MediaSessionId(5678);
        let delta2 = SessionInfoDelta::default();
        let create_res2 = sessions.create_or_update_session(
            discovery.clone(),
            id2,
            delta2,
            &create_session_control_proxy,
        );
        assert_matches!(create_res2, Ok(_));
        assert!(sessions.map.contains_key(&id2));

        // 1. Dummy id.
        let unknown_id = MediaSessionId(999);
        let no_state = sessions.clear_session(&unknown_id);
        assert_eq!(Some(id), sessions.active_session_id);
        assert!(no_state.is_none());

        // 2. Existing, but not active id.
        let existing_state = sessions.clear_session(&id2);
        assert_eq!(Some(id), sessions.active_session_id);
        assert!(existing_state.is_some());

        // 3. Existing and active id.
        let active_state = sessions.clear_session(&id);
        assert_eq!(None, sessions.active_session_id);
        assert!(active_state.is_some());
    }

    #[fuchsia::test]
    /// We only support one player id: `MEDIA_SESSION_ADDRESSED_PLAYER_ID`, so any
    /// calls to `set_addressed_player` with a different ID should result in an error.
    async fn test_set_addressed_player() {
        let (discovery, _stream) = create_proxy::<DiscoveryMarker>();

        // Create a new active session with default state.
        let id = MediaSessionId(1234);
        let mut sessions = create_session(discovery.clone(), id, true);

        let requested_player_id = fidl_avrcp::AddressedPlayerId { id: 10 };
        let res = sessions.set_addressed_player(requested_player_id);
        assert_matches!(res, Err(fidl_avrcp::TargetAvcError::RejectedInvalidPlayerId));

        let requested_player_id =
            fidl_avrcp::AddressedPlayerId { id: MEDIA_SESSION_ADDRESSED_PLAYER_ID };
        let res = sessions.set_addressed_player(requested_player_id);
        assert_eq!(res, Ok(()));

        // No active session.
        sessions = create_session(discovery.clone(), id, false);
        let requested_player_id =
            fidl_avrcp::AddressedPlayerId { id: MEDIA_SESSION_ADDRESSED_PLAYER_ID };
        let res = sessions.set_addressed_player(requested_player_id);
        assert_matches!(res, Err(fidl_avrcp::TargetAvcError::RejectedNoAvailablePlayers));
    }

    #[fuchsia::test]
    /// Getting the media items should return the same static response.
    async fn test_get_media_player_items() {
        let (discovery, _stream) = create_proxy::<DiscoveryMarker>();

        // Create a new active session with default state.
        let id = MediaSessionId(1234);
        let sessions = create_session(discovery.clone(), id, true);

        let res = sessions.get_media_player_items();
        let expected = vec![fidl_avrcp::MediaPlayerItem {
            player_id: Some(MEDIA_SESSION_ADDRESSED_PLAYER_ID),
            major_type: Some(fidl_avrcp::MajorPlayerType::AUDIO),
            sub_type: Some(fidl_avrcp::PlayerSubType::empty()),
            playback_status: Some(fidl_avrcp::PlaybackStatus::Stopped),
            displayable_name: Some(MEDIA_SESSION_DISPLAYABLE_NAME.to_string()),
            ..Default::default()
        }];
        assert_eq!(res, Ok(expected));
    }

    #[fuchsia::test]
    fn inspect_session_lifecycle_and_privacy() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(555_555_555));

        let inspector = Inspector::default();
        let sessions = MediaSessions::create()
            .with_inspect(inspector.root(), "media_sessions")
            .expect("can attach inspect");

        // Initial tree before starting the watcher has no active session or sessions.
        assert_data_tree!(@executor exec, inspector, root: {
            media_sessions: {
                addressed_player_id: u64::from(MEDIA_SESSION_ADDRESSED_PLAYER_ID),
                watcher_active: false,
                sessions: {},
                outstanding_notifications: {},
            }
        });

        let (discovery, _discovery_stream) = create_proxy::<DiscoveryMarker>();
        let (watcher_proxy, watcher_stream) =
            create_proxy_and_stream::<fidl_media::SessionsWatcherMarker>();
        let mut watch_fut = pin!(sessions.watch_media_sessions(discovery, watcher_stream));
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Pending);

        assert_data_tree!(@executor exec, inspector, root: {
            media_sessions: {
                addressed_player_id: u64::from(MEDIA_SESSION_ADDRESSED_PLAYER_ID),
                watcher_active: true,
                sessions: {},
                outstanding_notifications: {},
            }
        });

        // First update creates session 1234 and marks it active. Include all supported metadata
        // fields with sentinel values to verify raw strings are not exposed in Inspect.
        let delta1 = fidl_media::SessionInfoDelta {
            metadata: Some(fidl_media_types::Metadata {
                properties: vec![
                    fidl_media_types::Property {
                        label: fidl_media_types::METADATA_LABEL_TITLE.to_string(),
                        value: "Secret Title".to_string(),
                    },
                    fidl_media_types::Property {
                        label: fidl_media_types::METADATA_LABEL_ARTIST.to_string(),
                        value: "Secret Artist".to_string(),
                    },
                    fidl_media_types::Property {
                        label: fidl_media_types::METADATA_LABEL_ALBUM.to_string(),
                        value: "Secret Album".to_string(),
                    },
                    fidl_media_types::Property {
                        label: fidl_media_types::METADATA_LABEL_TRACK_NUMBER.to_string(),
                        value: "3".to_string(),
                    },
                    fidl_media_types::Property {
                        label: fidl_media_types::METADATA_LABEL_GENRE.to_string(),
                        value: "Secret Genre".to_string(),
                    },
                ],
            }),
            player_status: Some(create_player_status()),
            ..Default::default()
        };
        let mut send_fut = pin!(watcher_proxy.session_updated(1234, &delta1));
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Ready(Ok(())));

        assert_data_tree!(@executor exec, inspector, root: {
            media_sessions: {
                addressed_player_id: 1u64,
                watcher_active: true,
                active_session_id: 1234u64,
                sessions: {
                    "1234": {
                        play_status: {
                            playback_status: "Playing",
                            song_length_ms: 123u64,
                            song_position_ms: 55u64,
                            timeline_function: {
                                subject_time: 0i64,
                                reference_time: 500_000_000i64,
                                subject_delta: 1u64,
                                reference_delta: 1u64,
                            },
                        },
                        player_application_settings: {
                            repeat_status_mode: "Off",
                            shuffle_mode: "AllTrackShuffle",
                        },
                        media_info: {
                            track_id: 1u64,
                            has_title: true,
                            has_artist_name: true,
                            has_album_name: true,
                            has_track_number: true,
                            has_genre: true,
                        },
                        battery_status: "Normal",
                        updates_received: 1u64,
                        last_updated: 555_555_555i64,
                    },
                },
                outstanding_notifications: {},
            }
        });

        // Second update on session 1234 increments `updates_received` and updates `last_updated`.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(700_000_000));
        let delta1_repeat = fidl_media::SessionInfoDelta {
            player_status: Some(fidl_media::PlayerStatus {
                repeat_mode: Some(fidl_media::RepeatMode::Group),
                shuffle_on: Some(false),
                player_state: Some(fidl_media::PlayerState::Paused),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut send_fut = pin!(watcher_proxy.session_updated(1234, &delta1_repeat));
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Ready(Ok(())));

        // Non-active second session leaves `active_session_id` at 1234.
        let delta2 = fidl_media::SessionInfoDelta::default();
        let mut send_fut = pin!(watcher_proxy.session_updated(5678, &delta2));
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Ready(Ok(())));

        assert_data_tree!(@executor exec, inspector, root: {
            media_sessions: {
                addressed_player_id: 1u64,
                watcher_active: true,
                active_session_id: 1234u64,
                sessions: {
                    "1234": {
                        play_status: {
                            playback_status: "Paused",
                            song_position_ms: 200u64,
                            timeline_function: {
                                subject_time: 0i64,
                                reference_time: 500_000_000i64,
                                subject_delta: 1u64,
                                reference_delta: 1u64,
                            },
                        },
                        player_application_settings: {
                            repeat_status_mode: "GroupRepeat",
                            shuffle_mode: "Off",
                        },
                        media_info: {
                            track_id: 1u64,
                            has_title: true,
                            has_artist_name: true,
                            has_album_name: true,
                            has_track_number: true,
                            has_genre: true,
                        },
                        battery_status: "Normal",
                        updates_received: 2u64,
                        last_updated: 700_000_000i64,
                    },
                    "5678": {
                        play_status: {
                            playback_status: "Stopped",
                        },
                        player_application_settings: {
                            repeat_status_mode: "Off",
                            shuffle_mode: "Off",
                        },
                        media_info: {
                            track_id: u64::MAX,
                            has_title: false,
                            has_artist_name: false,
                            has_album_name: false,
                            has_track_number: false,
                            has_genre: false,
                        },
                        battery_status: "Normal",
                        updates_received: 1u64,
                        last_updated: 700_000_000i64,
                    },
                },
                outstanding_notifications: {},
            }
        });

        // Making 5678 locally active updates `active_session_id`.
        let delta2_active =
            fidl_media::SessionInfoDelta { is_locally_active: Some(true), ..Default::default() };
        let mut send_fut = pin!(watcher_proxy.session_updated(5678, &delta2_active));
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut send_fut), Poll::Ready(Ok(())));

        // Removing session 1234 removes only its node; 5678 remains active.
        let mut remove_fut = pin!(watcher_proxy.session_removed(1234));
        assert_matches!(exec.run_until_stalled(&mut remove_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut remove_fut), Poll::Ready(Ok(())));

        assert_data_tree!(@executor exec, inspector, root: {
            media_sessions: {
                addressed_player_id: 1u64,
                watcher_active: true,
                active_session_id: 5678u64,
                sessions: {
                    "5678": contains {
                        updates_received: 2u64,
                    },
                },
                outstanding_notifications: {},
            }
        });

        // Removing the active session clears both its node and `active_session_id`.
        let mut remove_fut = pin!(watcher_proxy.session_removed(5678));
        assert_matches!(exec.run_until_stalled(&mut remove_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut remove_fut), Poll::Ready(Ok(())));

        // Dropping the watcher proxy terminates `watch_media_sessions` and clears `watcher_active`.
        drop(watcher_proxy);
        assert_matches!(exec.run_until_stalled(&mut watch_fut), Poll::Ready(Ok(())));

        assert_data_tree!(@executor exec, inspector, root: {
            media_sessions: {
                addressed_player_id: 1u64,
                watcher_active: false,
                sessions: {},
                outstanding_notifications: {},
            }
        });
    }

    #[fuchsia::test]
    async fn inspect_outstanding_notifications_and_battery_status() {
        let inspector = Inspector::default();
        let (discovery, _request_stream) = create_proxy::<DiscoveryMarker>();
        let (mut proxy, mut stream) = create_proxy_and_stream::<TargetHandlerMarker>();

        let mut sessions = MediaSessionsInner::new()
            .with_inspect(inspector.root(), "media_sessions")
            .expect("can attach inspect");

        let id = MediaSessionId(42);
        let _ = sessions.update_target_session_id(Some(id));
        sessions
            .create_or_update_session(
                discovery,
                id,
                SessionInfoDelta::default(),
                &create_session_control_proxy,
            )
            .expect("create session");

        let (_fut_track, resp_track) =
            generate_empty_watch_notification(&mut proxy, &mut stream).await.expect("valid req");
        let (_fut_pas1, resp_pas1) =
            generate_empty_watch_notification(&mut proxy, &mut stream).await.expect("valid req");
        let (_fut_pas2, resp_pas2) =
            generate_empty_watch_notification(&mut proxy, &mut stream).await.expect("valid req");
        let (fut_batt, resp_batt) =
            generate_empty_watch_notification(&mut proxy, &mut stream).await.expect("valid req");

        assert_matches!(
            sessions.register_notification(
                NotificationEvent::TrackChanged,
                fidl_avrcp::Notification { track_id: Some(u64::MAX), ..Default::default() }.into(),
                0,
                resp_track,
            ),
            Ok(NotificationRegistration::Accepted)
        );
        let pas_current = fidl_avrcp::Notification {
            application_settings: Some(fidl_avrcp::PlayerApplicationSettings {
                shuffle_mode: Some(fidl_avrcp::ShuffleMode::Off),
                repeat_status_mode: Some(fidl_avrcp::RepeatStatusMode::Off),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_matches!(
            sessions.register_notification(
                NotificationEvent::PlayerApplicationSettingChanged,
                pas_current.clone().into(),
                0,
                resp_pas1,
            ),
            Ok(NotificationRegistration::Accepted)
        );
        assert_matches!(
            sessions.register_notification(
                NotificationEvent::PlayerApplicationSettingChanged,
                pas_current.into(),
                0,
                resp_pas2,
            ),
            Ok(NotificationRegistration::Accepted)
        );
        assert_matches!(
            sessions.register_notification(
                NotificationEvent::BattStatusChanged,
                fidl_avrcp::Notification {
                    battery_status: Some(fidl_avrcp::BatteryStatus::Normal),
                    ..Default::default()
                }
                .into(),
                0,
                resp_batt,
            ),
            Ok(NotificationRegistration::Accepted)
        );

        assert_data_tree!(inspector, root: {
            media_sessions: contains {
                active_session_id: 42u64,
                sessions: {
                    "42": contains {
                        battery_status: "Normal",
                    },
                },
                outstanding_notifications: {
                    TrackChanged: 1u64,
                    PlayerApplicationSettingChanged: 2u64,
                    BattStatusChanged: 1u64,
                },
            }
        });

        // Updating battery status updates the session inspect property and resolves BattStatusChanged.
        sessions.update_battery_status(fidl_avrcp::BatteryStatus::Critical);
        assert_matches!(
            fut_batt.await,
            Ok(Ok(fidl_avrcp::Notification {
                battery_status: Some(fidl_avrcp::BatteryStatus::Critical),
                ..
            }))
        );
        assert_data_tree!(inspector, root: {
            media_sessions: contains {
                sessions: {
                    "42": contains {
                        battery_status: "Critical",
                    },
                },
                outstanding_notifications: {
                    TrackChanged: 1u64,
                    PlayerApplicationSettingChanged: 2u64,
                },
            }
        });

        // Clearing responders empties the outstanding_notifications node.
        sessions.clear_notification_responders();
        assert_data_tree!(inspector, root: {
            media_sessions: contains {
                outstanding_notifications: {},
            }
        });
    }
}
