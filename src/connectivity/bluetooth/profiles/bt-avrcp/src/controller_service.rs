// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use bt_avctp::Error as AvctpError;
use fidl::endpoints::RequestStream;
use fidl_fuchsia_bluetooth_avrcp::*;
use fidl_fuchsia_bluetooth_avrcp_test::*;
use fuchsia_async as fasync;
use futures::future::{FutureExt, TryFutureExt};
use futures::stream::StreamExt;
use log::{debug, error, warn};
use std::collections::VecDeque;

use crate::packets::{PlaybackStatus as PacketPlaybackStatus, UNKNOWN_PLAYBACK_POSITION_MS};
use crate::peer::{Controller, ControllerEvent as PeerControllerEvent, PositionChangeSubscription};
use crate::types::PeerError;

const MS_PER_SECOND: u32 = 1000;

/// Per-client `TRACK_POS` notification subscription and throttling state.
///
/// Present while `Notifications::TRACK_POS` is enabled in `ControllerService::notification_filter`.
/// Dropping this value automatically unsubscribes from the peer.
struct PositionNotificationState {
    subscription: PositionChangeSubscription,
    interval_secs: u32,
    last_notified: Option<(fasync::MonotonicInstant, u32)>,
}

impl PositionNotificationState {
    fn new(subscription: PositionChangeSubscription, interval_secs: u32) -> Self {
        Self { subscription, interval_secs, last_notified: None }
    }

    /// Updates the requested notification interval and clears throttling state.
    fn set_interval(&mut self, interval_secs: u32) {
        self.interval_secs = interval_secs;
        self.last_notified = None;
        self.subscription.set_interval(interval_secs);
    }

    /// Clears throttling state so the next playback position event delivers immediately.
    fn reset(&mut self) {
        self.last_notified = None;
    }

    /// Records a playback position accepted for delivery at `now`.
    fn record_notified(&mut self, now: fasync::MonotonicInstant, pos: u32) {
        self.last_notified = Some((now, pos));
    }

    /// Returns true if a playback position update should be delivered at `now`.
    fn should_notify(&self, pos: u32, now: fasync::MonotonicInstant) -> bool {
        should_notify_playback_pos(self.interval_secs, self.last_notified, pos, now)
    }
}

/// Evaluates whether a `TRACK_POS` update should be delivered given the requested interval in
/// seconds and the most recently delivered `(timestamp, position_ms)` pair.
fn should_notify_playback_pos(
    interval_secs: u32,
    last_notified: Option<(fasync::MonotonicInstant, u32)>,
    pos: u32,
    now: fasync::MonotonicInstant,
) -> bool {
    if interval_secs == 0 {
        return true;
    }
    let Some((last_time, last_pos)) = last_notified else {
        return true;
    };
    if (last_pos == UNKNOWN_PLAYBACK_POSITION_MS) != (pos == UNKNOWN_PLAYBACK_POSITION_MS) {
        return true;
    }
    let min_interval = zx::MonotonicDuration::from_seconds(i64::from(interval_secs));
    if now - last_time >= min_interval {
        return true;
    }
    if last_pos == UNKNOWN_PLAYBACK_POSITION_MS {
        return false;
    }
    pos.abs_diff(last_pos) >= interval_secs.saturating_mul(MS_PER_SECOND)
}

fn avc_command_type_from_fidl(command_type: AvcCommandType) -> bt_avctp::AvcCommandType {
    match command_type {
        AvcCommandType::Control => bt_avctp::AvcCommandType::Control,
        AvcCommandType::Status => bt_avctp::AvcCommandType::Status,
        AvcCommandType::SpecificInquiry => bt_avctp::AvcCommandType::SpecificInquiry,
        AvcCommandType::Notify => bt_avctp::AvcCommandType::Notify,
        AvcCommandType::GeneralInquiry => bt_avctp::AvcCommandType::GeneralInquiry,
    }
}
impl From<PeerError> for ControllerError {
    fn from(e: PeerError) -> Self {
        match e {
            PeerError::PacketError(_) => ControllerError::PacketEncoding,
            PeerError::AvctpError(AvctpError::Timeout) => ControllerError::TimedOut,
            PeerError::AvctpError(
                AvctpError::PeerDisconnected | AvctpError::PeerWrite(zx::Status::PEER_CLOSED),
            ) => ControllerError::RemoteNotConnected,
            PeerError::AvctpError(_) => ControllerError::ProtocolError,
            PeerError::RemoteNotFound => ControllerError::RemoteNotConnected,
            PeerError::CommandNotSupported => ControllerError::CommandNotImplemented,
            PeerError::CommandFailed => ControllerError::CommandRejected,
            PeerError::ConnectionFailure(_) => ControllerError::ConnectionError,
            PeerError::UnexpectedResponse => ControllerError::UnexpectedResponse,
            _ => ControllerError::UnknownFailure,
        }
    }
}

/// FIDL wrapper for a internal PeerController for control-related tasks.
pub struct ControllerService {
    /// Handle to internal controller client for the remote peer.
    controller: Controller,

    /// Incoming FIDL request stream from the FIDL client.
    fidl_stream: ControllerRequestStream,

    /// List of subscribed notifications the FIDL controller client cares about.
    notification_filter: Notifications,

    /// The current count of outgoing notifications currently outstanding an not acknowledged by the
    /// FIDL client.
    /// Used as part of flow control for delivery of notifications to the client.
    notification_window_counter: u32,

    /// Current queue of outstanding notifications not received by the client. Used as part of flow
    /// control.
    // At some point this may change where we consolidate outgoing events if the FIDL client
    // can't keep up and falls behind instead of keeping a queue.
    notification_queue: VecDeque<(i64, PeerControllerEvent)>,

    /// Notification state cache. Current interim state for the remote target peer. Sent to the
    /// controller FIDL client when they set their notification filter.
    notification_state: Notification,

    /// Notification state last update timestamp.
    notification_state_timestamp: i64,

    /// Active `TRACK_POS` subscription and per-client throttling state while `TRACK_POS` is
    /// enabled in `notification_filter`.
    position_notifications: Option<PositionNotificationState>,
}

impl ControllerService {
    const EVENT_WINDOW_LIMIT: u32 = 3;

    pub fn new(controller: Controller, fidl_stream: ControllerRequestStream) -> Self {
        Self {
            controller,
            fidl_stream,
            notification_filter: Notifications::empty(),
            notification_window_counter: 0,
            notification_queue: VecDeque::new(),
            notification_state: Notification::default(),
            notification_state_timestamp: 0,
            position_notifications: None,
        }
    }

    fn browse_to_controller_error(src: BrowseControllerError) -> ControllerError {
        match src {
            BrowseControllerError::UnknownFailure => ControllerError::UnknownFailure,
            BrowseControllerError::TimedOut => ControllerError::TimedOut,
            BrowseControllerError::RemoteNotConnected => ControllerError::RemoteNotConnected,
            BrowseControllerError::CommandNotImplemented => ControllerError::CommandNotImplemented,
            BrowseControllerError::CommandRejected => ControllerError::CommandRejected,
            BrowseControllerError::CommandUnexpected => ControllerError::CommandUnexpected,
            BrowseControllerError::PacketEncoding => ControllerError::PacketEncoding,
            BrowseControllerError::ProtocolError => ControllerError::ProtocolError,
            BrowseControllerError::ConnectionError => ControllerError::ConnectionError,
            _ => ControllerError::CommandRejected,
        }
    }

    async fn handle_fidl_request(&mut self, request: ControllerRequest) -> Result<(), Error> {
        match request {
            ControllerRequest::GetPlayerApplicationSettings { attribute_ids, responder } => {
                let ids = attribute_ids.into_iter().map(Into::into).collect();
                match self.controller.get_player_application_settings(ids).await {
                    Ok(response) => responder.send(Ok(&response.into())),
                    Err(e) => responder.send(Err(e.into())),
                }?;
            }
            ControllerRequest::SetPlayerApplicationSettings { requested_settings, responder } => {
                let settings = crate::packets::PlayerApplicationSettings::from(&requested_settings);
                match self.controller.set_player_application_settings(settings).await {
                    Ok(response) => responder.send(Ok(&response.into())),
                    Err(e) => responder.send(Err(e.into())),
                }?;
            }
            ControllerRequest::GetMediaAttributes { responder } => {
                if self.controller.get_browsed_player().is_err() {
                    match self.controller.get_media_attributes().await {
                        Ok(r) => return Ok(responder.send(Ok(&r))?),
                        Err(e) => return Ok(responder.send(Err(e.into()))?),
                    }
                }

                let result = if let Some(id) = self.notification_state.track_id {
                    self.controller
                        .get_item_attributes(id)
                        .await
                        .map_err(Self::browse_to_controller_error)
                } else {
                    error!(
                        "Cannot get media attributes because currently playing track UID is unknown."
                    );
                    Err(ControllerError::InvalidArguments)
                };
                match result {
                    Ok(r) => responder.send(Ok(&r)),
                    Err(e) => responder.send(Err(e.into())),
                }?;
            }
            ControllerRequest::GetPlayStatus { responder } => {
                match self.controller.get_play_status().await {
                    Ok(response) => responder.send(Ok(&response)),
                    Err(e) => responder.send(Err(e.into())),
                }?;
            }
            ControllerRequest::InformBatteryStatus { battery_status, responder } => {
                responder.send(
                    self.controller
                        .inform_battery_status(battery_status)
                        .await
                        .map_err(ControllerError::from),
                )?;
            }
            ControllerRequest::SetNotificationFilter {
                notifications,
                position_change_interval,
                control_handle: _,
            } => {
                self.notification_filter = notifications;
                if notifications.contains(Notifications::TRACK_POS) {
                    match &mut self.position_notifications {
                        Some(state) => state.set_interval(position_change_interval),
                        None => {
                            self.position_notifications = Some(PositionNotificationState::new(
                                self.controller.subscribe_position_change(position_change_interval),
                                position_change_interval,
                            ));
                        }
                    }
                    self.notification_state.pos = self.controller.cached_playback_position();
                } else {
                    self.position_notifications = None;
                    self.notification_state.pos = None;
                }
                self.send_notification_cache()?;
            }
            ControllerRequest::NotifyNotificationHandled { control_handle: _ } => {
                debug_assert!(self.notification_window_counter != 0);
                self.notification_window_counter -= 1;
                if self.notification_window_counter < Self::EVENT_WINDOW_LIMIT {
                    match self.notification_queue.pop_front() {
                        Some((timestamp, event)) => {
                            self.handle_controller_event(timestamp, event).await?;
                        }
                        None => {}
                    }
                }
            }
            ControllerRequest::SetAddressedPlayer { player_id: _, responder } => {
                responder.send(Err(ControllerError::CommandNotImplemented))?;
            }
            ControllerRequest::SetAbsoluteVolume { requested_volume, responder } => {
                responder.send(
                    self.controller
                        .set_absolute_volume(requested_volume)
                        .await
                        .map_err(ControllerError::from),
                )?;
            }
            ControllerRequest::SendCommand { command, responder } => {
                responder.send(
                    self.controller
                        .send_keypress(command.into_primitive())
                        .await
                        .map_err(ControllerError::from),
                )?;
            }
        };
        Ok(())
    }

    fn update_notification_from_controller_event(
        notification: &mut Notification,
        event: &PeerControllerEvent,
    ) {
        match event {
            PeerControllerEvent::PlaybackStatusChanged(playback_status) => {
                notification.status = Some(match playback_status {
                    PacketPlaybackStatus::Stopped => PlaybackStatus::Stopped,
                    PacketPlaybackStatus::Playing => PlaybackStatus::Playing,
                    PacketPlaybackStatus::Paused => PlaybackStatus::Paused,
                    PacketPlaybackStatus::FwdSeek => PlaybackStatus::FwdSeek,
                    PacketPlaybackStatus::RevSeek => PlaybackStatus::RevSeek,
                    PacketPlaybackStatus::Error => PlaybackStatus::Error,
                });
            }
            PeerControllerEvent::TrackIdChanged(track_id) => {
                notification.track_id = Some(*track_id);
            }
            PeerControllerEvent::PlaybackPosChanged(pos) => {
                notification.pos = Some(*pos);
            }
            PeerControllerEvent::VolumeChanged(volume) => {
                notification.volume = Some(*volume);
            }
            PeerControllerEvent::AvailablePlayersChanged => {
                notification.available_players_changed = Some(true)
            }
            PeerControllerEvent::AddressedPlayerChanged(player_id) => {
                notification.addressed_player = Some(*player_id);
            }
        }
    }

    async fn handle_controller_event(
        &mut self,
        timestamp: i64,
        event: PeerControllerEvent,
    ) -> Result<(), Error> {
        match event {
            PeerControllerEvent::AvailablePlayersChanged => {
                if self.controller.is_browse_connected() {
                    // TODO(https://fxbug.dev/42081024): get all the available players instead of just 10.
                    if let Err(e) = self.controller.get_media_player_items(0, 9, true).await {
                        debug!(e:?; "Failed to get updated media player items");
                    }
                }
            }
            PeerControllerEvent::AddressedPlayerChanged(id) => {
                if self.controller.is_browse_connected() {
                    if let Err(e) = self.controller.set_browsed_player(id).await {
                        debug!(e:?; "Failed to set browsed player to addressed player {id:?}. Clearing previously set browsed player");
                    }
                } else {
                    self.controller.clear_browsed_player();
                }
            }
            _ => {}
        };
        self.notification_window_counter += 1;
        let control_handle: ControllerControlHandle = self.fidl_stream.control_handle();
        let mut notification = Notification::default();
        Self::update_notification_from_controller_event(&mut notification, &event);
        control_handle.send_on_notification(timestamp, &notification).map_err(Error::from)
    }

    fn cache_controller_notification_state(&mut self, event: &PeerControllerEvent) {
        self.notification_state_timestamp = fuchsia_runtime::utc_time().into_nanos();
        Self::update_notification_from_controller_event(&mut self.notification_state, &event);
        if matches!(
            event,
            PeerControllerEvent::PlaybackStatusChanged(_)
                | PeerControllerEvent::TrackIdChanged(_)
                | PeerControllerEvent::AddressedPlayerChanged(_)
        ) {
            if let Some(state) = &mut self.position_notifications {
                state.reset();
            }
        }
    }

    fn send_notification_cache(&mut self) -> Result<(), Error> {
        if self.notification_state_timestamp > 0 {
            let control_handle: ControllerControlHandle = self.fidl_stream.control_handle();

            let mut notification = Notification::default();

            if self.notification_filter.contains(Notifications::PLAYBACK_STATUS) {
                notification.status = self.notification_state.status;
            }

            if self.notification_filter.contains(Notifications::TRACK) {
                notification.track_id = self.notification_state.track_id;
            }

            if let Some(state) = &mut self.position_notifications {
                notification.pos = self.notification_state.pos;
                if let Some(pos) = notification.pos {
                    state.record_notified(fasync::MonotonicInstant::now(), pos);
                }
            }

            if self.notification_filter.contains(Notifications::VOLUME) {
                notification.volume = self.notification_state.volume;
            }

            if self.notification_filter.contains(Notifications::AVAILABLE_PLAYERS) {
                notification.available_players_changed =
                    self.notification_state.available_players_changed;
            }

            self.notification_window_counter += 1;
            return control_handle
                .send_on_notification(self.notification_state_timestamp, &notification)
                .map_err(Error::from);
        }
        Ok(())
    }

    /// Returns true if the event should be dispatched.
    fn filter_controller_event(&self, event: &PeerControllerEvent) -> bool {
        match *event {
            PeerControllerEvent::PlaybackStatusChanged(_) => {
                self.notification_filter.contains(Notifications::PLAYBACK_STATUS)
            }
            PeerControllerEvent::TrackIdChanged(_) => {
                self.notification_filter.contains(Notifications::TRACK)
            }
            PeerControllerEvent::PlaybackPosChanged(_) => {
                self.notification_filter.contains(Notifications::TRACK_POS)
            }
            PeerControllerEvent::VolumeChanged(_) => {
                self.notification_filter.contains(Notifications::VOLUME)
            }
            PeerControllerEvent::AvailablePlayersChanged => {
                self.notification_filter.contains(Notifications::AVAILABLE_PLAYERS)
            }
            PeerControllerEvent::AddressedPlayerChanged(_) => {
                self.notification_filter.contains(Notifications::ADDRESSED_PLAYER)
            }
        }
    }

    /// Returns true if `event` passes both the client's notification filter and per-client
    /// `TRACK_POS` interval throttling, updating throttling state when a position event is
    /// accepted.
    fn accept_controller_event(&mut self, event: &PeerControllerEvent) -> bool {
        if !self.filter_controller_event(event) {
            return false;
        }
        if let PeerControllerEvent::PlaybackPosChanged(pos) = *event {
            let Some(state) = &mut self.position_notifications else {
                return false;
            };
            let now = fasync::MonotonicInstant::now();
            if !state.should_notify(pos, now) {
                return false;
            }
            state.record_notified(now, pos);
        }
        true
    }

    async fn process_controller_event(&mut self, event: PeerControllerEvent) -> Result<(), Error> {
        self.cache_controller_notification_state(&event);
        if self.accept_controller_event(&event) {
            let timestamp = fuchsia_runtime::utc_time().into_nanos();
            if self.notification_window_counter > Self::EVENT_WINDOW_LIMIT {
                self.notification_queue.push_back((timestamp, event));
            } else {
                self.handle_controller_event(timestamp, event).await?;
            }
        }
        Ok(())
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        let mut controller_events = self.controller.add_event_listener();
        loop {
            futures::select! {
                req = self.fidl_stream.next() => {
                    match req {
                        Some(req) => {
                            let req = req?;
                            if matches!(req, ControllerRequest::SetNotificationFilter { .. }) {
                                // Process any peer events queued before the filter changes so a
                                // stale buffered PlaybackPosChanged is not delivered after
                                // TRACK_POS is enabled.
                                while let Some(event) = controller_events.try_recv() {
                                    self.process_controller_event(event).await?;
                                }
                            }
                            self.handle_fidl_request(req).await?;
                        }
                        None => return Ok(()),
                    }
                }
                event = controller_events.select_next_some() => {
                    self.process_controller_event(event).await?;
                }
                complete => { return Ok(()); }
            }
        }
    }
}

/// FIDL wrapper for a internal PeerController for the test (ControllerExt) interface methods.
pub struct ControllerExtService {
    pub controller: Controller,
    pub fidl_stream: ControllerExtRequestStream,
}

impl ControllerExtService {
    async fn handle_fidl_request(&self, request: ControllerExtRequest) -> Result<(), Error> {
        match request {
            ControllerExtRequest::IsConnected { responder } => {
                responder.send(self.controller.is_control_connected())?;
            }
            ControllerExtRequest::GetEventsSupported { responder } => {
                let res = self.controller.get_supported_events().await;
                match res {
                    Ok(events) => responder.send(Ok(&events
                        .iter()
                        .filter_map(|e| NotificationEvent::from_primitive(u8::from(e)))
                        .collect::<Vec<_>>()))?,
                    Err(peer_error) => responder.send(Err(ControllerError::from(peer_error)))?,
                }
            }
            ControllerExtRequest::SendRawVendorDependentCommand {
                command_type,
                pdu_id,
                command,
                responder,
            } => {
                responder.send(
                    match self
                        .controller
                        .send_raw_vendor_command(
                            avc_command_type_from_fidl(command_type),
                            pdu_id,
                            &command[..],
                        )
                        .await
                    {
                        Ok(ref response) => Ok(response),
                        Err(e) => Err(ControllerError::from(e)),
                    },
                )?;
            }
        };
        Ok(())
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        loop {
            futures::select! {
                req = self.fidl_stream.select_next_some() => {
                    self.handle_fidl_request(req?).await?;
                }
                complete => { return Ok(()); }
            }
        }
    }
}

/// Spawns a future that facilitates communication between a PeerController and a FIDL client.
pub fn spawn_service(
    controller: Controller,
    fidl_stream: ControllerRequestStream,
) -> fasync::Task<()> {
    fasync::Task::spawn(
        async move {
            let mut acc = ControllerService::new(controller, fidl_stream);
            acc.run().await?;
            Ok(())
        }
        .boxed()
        .unwrap_or_else(|e: anyhow::Error| warn!("AVRCP client controller finished: {:?}", e)),
    )
}

/// Spawns a future that facilitates communication between a PeerController and a test FIDL client.
pub fn spawn_ext_service(
    controller: Controller,
    fidl_stream: ControllerExtRequestStream,
) -> fasync::Task<()> {
    fasync::Task::spawn(
        async move {
            let mut acc = ControllerExtService { controller, fidl_stream };
            let res = acc.run().await;
            res?;
            Ok(())
        }
        .boxed()
        .unwrap_or_else(|e: anyhow::Error| warn!("AVRCP test client controller finished: {:?}", e)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packets::*;
    use crate::peer::tests::*;
    use crate::peer::{MAX_CONNECTION_EST_TIME, RemotePeerHandle};
    use crate::peer_manager::TargetDelegate;
    use assert_matches::assert_matches;
    use async_test_helpers::run_while;
    use async_utils::PollExt;
    use bt_avctp::{
        AvcCommand, AvcCommandStream, AvcOpCode, AvcPacketType, AvcPeer, AvcResponseType, AvctpPeer,
    };
    use bt_channel_test_support::{Transport, create_test_channels};
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_bluetooth_bredr::ProfileMarker;
    use fuchsia_async::DurationExt;
    use fuchsia_bluetooth::profile::Psm;
    use fuchsia_bluetooth::profile::avrcp::{
        AvrcpProtocolVersion, AvrcpService, AvrcpTargetFeatures,
    };
    use fuchsia_bluetooth::types::PeerId;
    use futures::TryStreamExt;
    use packet_encoding::Decodable;
    use std::collections::HashMap;
    use std::pin::pin;
    use std::sync::Arc;
    use test_case::test_case;
    use test_profile_server::TestProfileServer;

    /// Sets up control and browse connections for a peer acting as AVRCP Target role.
    fn set_up(transport: Transport) -> (Controller, AvcPeer, AvctpPeer) {
        let (profile_proxy, mut _profile_requests) = create_proxy_and_stream::<ProfileMarker>();
        let peer = RemotePeerHandle::spawn_peer(
            PeerId(0x1),
            Arc::new(TargetDelegate::new()),
            profile_proxy,
        );
        peer.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        let (local_avc, remote_avc) = create_test_channels(transport);
        let (local_avctp, remote_avctp) = create_test_channels(transport);

        let remote_avc_peer = AvcPeer::new(remote_avc);
        let remote_avctp_peer = AvctpPeer::new(remote_avctp);

        peer.set_control_connection(AvcPeer::new(local_avc));
        peer.set_browse_connection(local_avctp);

        let controller = Controller::new(peer);

        (controller, remote_avc_peer, remote_avctp_peer)
    }

    /// Tests that the client stream handler will spawn a controller when a controller request
    /// successfully sets up a controller.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn run_client(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        // Set up for testing.
        let controller = set_up(transport).0;

        // Initialize client.
        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);
        let run_fut = pin!(client.run());

        // Verify that the client can process a request.
        let request_fut = proxy.set_addressed_player(1);
        let (_, mut run_fut) = run_while(&mut exec, run_fut, request_fut);

        // Verify that the client is still running.
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
    }

    /// Tests that the client stream handler will spawn a test controller when a
    /// controller request successfully sets up a controller.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn run_ext_client(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        // Set up testing.
        let controller = set_up(transport).0;

        // Initialize client.
        let (proxy, server) = create_proxy_and_stream::<ControllerExtMarker>();
        let mut client = ControllerExtService { controller, fidl_stream: server };

        let run_fut = pin!(client.run());

        // Verify that the client can process a request.
        let request_fut = proxy.is_connected();
        let (_, mut run_fut) = run_while(&mut exec, run_fut, request_fut);

        // Verify that the client is still running.
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
    }

    /// Tests that the notification object is updated based on the controller
    /// event value.
    #[fuchsia::test]
    fn update_notification_from_controller_event() {
        // Available players changed.
        let mut notification = Notification::default();
        let some_event = PeerControllerEvent::AvailablePlayersChanged;
        ControllerService::update_notification_from_controller_event(
            &mut notification,
            &some_event,
        );
        assert_eq!(
            notification,
            Notification { available_players_changed: Some(true), ..Default::default() }
        );

        // Addressed player changed.
        let mut notification = Notification::default();
        let some_event = PeerControllerEvent::AddressedPlayerChanged(4);
        ControllerService::update_notification_from_controller_event(
            &mut notification,
            &some_event,
        );
        assert_eq!(notification, Notification { addressed_player: Some(4), ..Default::default() });
    }

    /// Tests that the notification object is updated based on the controller
    /// event value.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn handle_controller_event(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();

        // Initially expect some outgoing commands as part of peer spawn.
        // Expect get folder items command with media player scope.
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        // Initialize client.
        let (_proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);

        // When available players changed notification is sent, available players are fetched.
        {
            let handle_available_players = client.handle_controller_event(
                fuchsia_runtime::utc_time().into_nanos(),
                PeerControllerEvent::AvailablePlayersChanged,
            );
            let mut handle_available_players = pin!(handle_available_players);
            exec.run_until_stalled(&mut handle_available_players)
                .expect_pending("should be pending");

            let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
            let params = decode_avctp_command(&command, PduId::GetFolderItems);
            let cmd =
                GetFolderItemsCommand::decode(&params).expect("should have received valid command");
            assert_matches!(cmd.scope(), Scope::MediaPlayerList);
            let mock_resp = GetFolderItemsResponse::new_success(1, vec![]);
            send_avctp_response(PduId::GetFolderItems, &mock_resp, &command);

            let _ = exec.run_until_stalled(&mut handle_available_players).expect("should be ready");
        }

        // When addressed player is changed, browsed player is updated.
        {
            let handle_addressed_player = client.handle_controller_event(
                fuchsia_runtime::utc_time().into_nanos(),
                PeerControllerEvent::AddressedPlayerChanged(1004),
            );
            let mut handle_addressed_player = pin!(handle_addressed_player);
            exec.run_until_stalled(&mut handle_addressed_player)
                .expect_pending("should be pending");

            let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
            let params = decode_avctp_command(&command, PduId::SetBrowsedPlayer);
            let cmd = SetBrowsedPlayerCommand::decode(&params)
                .expect("should have received valid command");
            assert_matches!(cmd.player_id(), 1004);
            let mock_resp =
                SetBrowsedPlayerResponse::new_success(0, 1, vec![]).expect("should not fail");
            send_avctp_response(PduId::SetBrowsedPlayer, &mock_resp, &command);

            let _ = exec.run_until_stalled(&mut handle_addressed_player).expect("should be ready");
        }
    }

    /// Tests that controller events are filtered based on the notification
    /// filter set on the server.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn filter_controller_event(transport: Transport) {
        let _exec = fasync::TestExecutor::new();

        // Set up for testing.
        let controller = set_up(transport).0;

        // Initialize client.
        let (_proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);

        // Set test filter.
        client.notification_filter = Notifications::PLAYBACK_STATUS
            | Notifications::TRACK
            | Notifications::CONNECTION
            | Notifications::AVAILABLE_PLAYERS;

        // Since notification filter includes available players changed event, should have returned true.
        // {
        let included_event = PeerControllerEvent::AvailablePlayersChanged;
        assert!(client.filter_controller_event(&included_event));
        // }

        // Since notification filter does not include volume changed event, should have returned false.
        let excluded_event = PeerControllerEvent::VolumeChanged(2);
        assert!(!client.filter_controller_event(&excluded_event));
    }

    /// Tests getting media attributes through the control channel, which happens.
    /// when the browsed player is not set.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_media_attributes_control_channel(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();

        // Initially expect some outgoing commands as part of peer spawn.
        // Expect get folder items command with media player scope.
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        // Initialize client.
        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);
        let run_fut = client.run();
        let mut run_fut = pin!(run_fut);
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");

        // Verify that `GetElementAttributes` command is sent when browsed player is not set.
        let mut request_fut = proxy.get_media_attributes();
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
        exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

        let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        let (pdu_id, _) = decode_avc_vendor_command(&command).expect("should be ok");
        assert_eq!(pdu_id, PduId::GetElementAttributes);
    }

    /// Tests getting media attributes through the browse channel, which happens.
    /// when the browsed player and track ID are set.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_media_attributes_browse_channel(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();

        // Initially expect some outgoing commands as part of peer spawn.
        // Expect get folder items command with media player scope.
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        // Set the browsed player for test.
        {
            let setup_fut = controller.set_browsed_player(1);
            let mut setup_fut = pin!(setup_fut);
            exec.run_until_stalled(&mut setup_fut).expect_pending("should be pending");
            let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
            let _ = decode_avctp_command(&command, PduId::SetBrowsedPlayer);
            let mock_resp =
                SetBrowsedPlayerResponse::new_success(0, 0, vec![]).expect("should be ok");
            send_avctp_response(PduId::SetBrowsedPlayer, &mock_resp, &command);
            let _ = exec.run_until_stalled(&mut setup_fut).expect("should be ready");
        }

        // Initialize client.
        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);
        client.cache_controller_notification_state(&PeerControllerEvent::TrackIdChanged(2));
        let run_fut = client.run();
        let mut run_fut = pin!(run_fut);
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");

        {
            // Verify that `GetElementAttributes` command is sent when browsed player is not set.
            let mut request_fut = proxy.get_media_attributes();
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
            let _ = decode_avctp_command(&command, PduId::GetItemAttributes);
        }
    }

    /// Tests that an unanswered vendor-dependent command times out with `TimedOut`,
    /// frees its AVCTP transaction label, and does not wedge subsequent requests on
    /// `ControllerService`.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn vendor_dependent_command_timeout_recovers(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);
        let mut run_fut = pin!(client.run());
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");

        // Issue 16 unanswered requests (matching bt-avctp's MAX_TRANSACTIONS = 16) to verify
        // both timeout recovery and AVCTP transaction label cleanup.
        let mut unanswered_commands = Vec::new();
        for _ in 0..16 {
            let mut request_fut = proxy.get_media_attributes();
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            let (pdu_id, _) = decode_avc_vendor_command(&command).expect("should decode");
            assert_eq!(pdu_id, PduId::GetElementAttributes);
            // Hold onto the command without replying so the channel stays open.
            unanswered_commands.push(command);

            // Before the timeout expires, the request should still be pending.
            exec.set_fake_time(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(500),
            ));
            let _ = exec.wake_expired_timers();
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should still be pending");

            // Advance past the command response timeout.
            exec.set_fake_time(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_seconds(2),
            ));
            let _ = exec.wake_expired_timers();
            exec.run_until_stalled(&mut run_fut).expect_pending("service should keep running");
            assert_matches!(
                exec.run_until_stalled(&mut request_fut).expect("timed-out request should finish"),
                Ok(Err(ControllerError::TimedOut))
            );
        }

        // A 17th request should still succeed once the peer responds.
        let mut play_status_fut = proxy.get_play_status();
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
        exec.run_until_stalled(&mut play_status_fut).expect_pending("should be pending");

        let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        let (pdu_id, _) = decode_avc_vendor_command(&command).expect("should decode");
        assert_eq!(pdu_id, PduId::GetPlayStatus);
        let resp = GetPlayStatusResponse {
            song_length: 100,
            song_position: SONG_POSITION_NOT_SUPPORTED,
            playback_status: crate::packets::PlaybackStatus::Playing,
        }
        .encode_packet()
        .expect("should encode");
        let _ = command
            .send_response(bt_avctp::AvcResponseType::ImplementedStable, &resp[..])
            .expect("should send response");

        exec.run_until_stalled(&mut run_fut).expect_pending("service should keep running");
        let status = exec
            .run_until_stalled(&mut play_status_fut)
            .expect("follow-up request should finish")
            .expect("FIDL call should succeed")
            .expect("play status should succeed");
        assert_eq!(status.song_length, Some(100));
        assert_eq!(
            status.playback_status,
            Some(fidl_fuchsia_bluetooth_avrcp::PlaybackStatus::Playing)
        );
    }

    #[fuchsia::test]
    fn disconnecting_fidl_client_drops_position_subscription() {
        let mut exec = fasync::TestExecutor::new();

        let (peer, _remote_avc, mut avc_cmd_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(0x2),
            &[NotificationEventId::EventPlaybackPosChanged],
        );
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut service_task = spawn_service(peer.get_controller(), server);
        exec.run_until_stalled(&mut service_task).expect_pending("service running");

        proxy
            .set_notification_filter(Notifications::TRACK_POS, 5)
            .expect("set_notification_filter");
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), 5);

        send_pos_notification(&pos_cmd, AvcResponseType::Interim, 1_000);
        exec.run_until_stalled(&mut service_task).expect_pending("service running");
        assert_eq!(peer.get_controller().cached_playback_position(), Some(1_000));

        // Dropping the FIDL proxy while no further peer events arrive must terminate the service
        // task immediately so the peer's TRACK_POS subscription is dropped.
        drop(proxy);
        exec.run_until_stalled(&mut service_task)
            .expect("service should exit on client disconnect");

        // When the in-flight registration completes with CHANGED, the peer parks instead of
        // re-registering and clears the cached playback position.
        send_pos_notification(&pos_cmd, AvcResponseType::Changed, 6_000);
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);
        assert_eq!(peer.get_controller().cached_playback_position(), None);
    }

    #[fuchsia::test]
    fn set_notification_filter_drains_stale_buffered_playback_pos() {
        let mut exec = fasync::TestExecutor::new();

        // Repeat so futures::select! exercises the fidl_stream-before-controller_events branch
        // with overwhelming probability.
        for iteration in 0..16u64 {
            let (peer, _remote_avc, mut avc_cmd_stream) = setup_connected_target_with_events(
                &mut exec,
                PeerId(0x20 + iteration),
                &[NotificationEventId::EventPlaybackPosChanged],
            );

            // Another subscriber starts EventPlaybackPosChanged on the peer.
            let peer_controller = peer.get_controller();
            let sub1 = peer_controller.subscribe_position_change(5);
            let (pos_cmd1, register1) =
                expect_register_notification(&mut exec, &mut avc_cmd_stream);
            assert_eq!(register1.event_id(), &NotificationEventId::EventPlaybackPosChanged);

            let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
            let mut fidl_events = proxy.take_event_stream();
            let _service_task = spawn_service(peer.get_controller(), server);
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

            // Suspend ControllerService::run inside handle_fidl_request on an in-flight RPC.
            let mut play_status_fut = proxy.get_play_status();
            let _ = exec.run_until_stalled(&mut play_status_fut);
            let play_status_cmd = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            let (pdu_id, _) = decode_avc_vendor_command(&play_status_cmd).expect("valid vendor");
            assert_eq!(pdu_id, PduId::GetPlayStatus);

            // While ControllerService is awaiting GetPlayStatus, broadcast a PlaybackPosChanged
            // (buffering it in controller_events), then drop the only subscriber and complete
            // CHANGED so EventPlaybackPosChanged parks and clears the peer cache.
            send_pos_notification(&pos_cmd1, AvcResponseType::Interim, 4_500);
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            assert_eq!(peer_controller.cached_playback_position(), Some(4_500));

            drop(sub1);
            send_pos_notification(&pos_cmd1, AvcResponseType::Changed, 9_500);
            expect_no_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(peer_controller.cached_playback_position(), None);

            // Queue SetNotificationFilter(TRACK_POS) and complete GetPlayStatus so both
            // fidl_stream and controller_events are ready when run() returns to select!.
            proxy
                .set_notification_filter(Notifications::TRACK_POS, 5)
                .expect("set_notification_filter");
            play_status_cmd
                .send_response(AvcResponseType::NotImplemented, &[])
                .expect("send play status response");
            let _ = exec.run_until_stalled(&mut play_status_fut).expect("play status complete");

            // Enabling TRACK_POS registers a fresh EventPlaybackPosChanged.
            let (pos_cmd2, register2) =
                expect_register_notification(&mut exec, &mut avc_cmd_stream);
            assert_eq!(register2.event_id(), &NotificationEventId::EventPlaybackPosChanged);
            assert_eq!(register2.playback_interval(), 5);

            // The initial cache notification sent by SetNotificationFilter must have pos == None,
            // and no stale buffered pos (4_500) may be emitted before the fresh INTERIM arrives.
            let event = exec
                .run_until_stalled(&mut fidl_events.next())
                .expect("expected cache OnNotification")
                .expect("event stream open")
                .expect("valid FIDL event");
            assert_matches!(
                event,
                ControllerEvent::OnNotification { notification, .. } if notification.pos.is_none()
            );
            proxy.notify_notification_handled().expect("ack cache notification");
            exec.run_until_stalled(&mut fidl_events.next())
                .expect_pending("stale buffered PlaybackPosChanged must not be delivered");

            // Once the fresh INTERIM arrives, the new position is delivered.
            send_pos_notification(&pos_cmd2, AvcResponseType::Interim, 12_000);
            let event = exec
                .run_until_stalled(&mut fidl_events.next())
                .expect("expected fresh INTERIM OnNotification")
                .expect("event stream open")
                .expect("valid FIDL event");
            assert_matches!(
                event,
                ControllerEvent::OnNotification { notification, .. } if notification.pos == Some(12_000)
            );
        }
    }

    /// Tests that `AvailablePlayersChanged` and `AddressedPlayerChanged` forward notifications to
    /// the FIDL client without initiating an outgoing browse connection on a control-only peer.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn handle_controller_event_without_browse_connection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (profile_proxy, mut profile_server) = TestProfileServer::create_endpoints();
        let peer = RemotePeerHandle::spawn_peer(
            PeerId(0x1),
            Arc::new(TargetDelegate::new()),
            profile_proxy,
        );
        peer.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        let (local_avc, _remote_avc) = create_test_channels(transport);
        peer.set_control_connection(AvcPeer::new(local_avc));
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer.is_control_connected());
        assert!(!peer.is_browse_connected());

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut events = proxy.take_event_stream();
        let mut client = ControllerService::new(Controller::new(peer.clone()), server);

        {
            let mut handle_available = pin!(
                client.handle_controller_event(100, PeerControllerEvent::AvailablePlayersChanged,)
            );
            let res = exec.run_until_stalled(&mut handle_available);
            assert_matches!(res, std::task::Poll::Ready(Ok(())));
        }
        let event = exec.run_until_stalled(&mut events.next()).expect("event ready");
        assert_matches!(
            event,
            Some(Ok(ControllerEvent::OnNotification {
                timestamp: 100,
                notification: Notification { available_players_changed: Some(true), .. },
            }))
        );

        {
            let mut handle_addressed =
                pin!(client.handle_controller_event(
                    200,
                    PeerControllerEvent::AddressedPlayerChanged(1004),
                ));
            let res = exec.run_until_stalled(&mut handle_addressed);
            assert_matches!(res, std::task::Poll::Ready(Ok(())));
        }
        let event = exec.run_until_stalled(&mut events.next()).expect("event ready");
        assert_matches!(
            event,
            Some(Ok(ControllerEvent::OnNotification {
                timestamp: 200,
                notification: Notification { addressed_player: Some(1004), .. },
            }))
        );

        // Neither event should have triggered an outgoing browse connection attempt.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let mut next_request_fut = pin!(profile_server.next());
        exec.run_until_stalled(&mut next_request_fut)
            .expect_pending("no outgoing browse connection should be requested");
        assert!(!peer.is_browse_connected());
    }

    /// Tests that `GetMediaAttributes` falls back to the control channel after the browse channel
    /// disconnects (and clears the cached browsed player).
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_media_attributes_falls_back_to_control_after_browse_disconnect(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        // Set the browsed player so browse channel would normally be used.
        {
            let setup_fut = controller.set_browsed_player(1);
            let mut setup_fut = pin!(setup_fut);
            exec.run_until_stalled(&mut setup_fut).expect_pending("should be pending");
            let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
            let _ = decode_avctp_command(&command, PduId::SetBrowsedPlayer);
            let mock_resp =
                SetBrowsedPlayerResponse::new_success(0, 0, vec![]).expect("should be ok");
            send_avctp_response(PduId::SetBrowsedPlayer, &mock_resp, &command);
            let _ = exec.run_until_stalled(&mut setup_fut).expect("should be ready");
        }
        assert!(controller.get_browsed_player().is_ok());

        // Disconnect the browse channel.
        drop(avctp_cmd_stream);
        drop(remote_avctp_peer);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!controller.is_browse_connected());
        assert_matches!(
            controller.get_browsed_player(),
            Err(BrowseControllerError::RemoteNotConnected)
        );

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);
        client.cache_controller_notification_state(&PeerControllerEvent::TrackIdChanged(2));
        let mut run_fut = pin!(client.run());
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");

        let mut request_fut = proxy.get_media_attributes();
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
        exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

        let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        let (pdu_id, _) = decode_avc_vendor_command(&command).expect("should be ok");
        assert_eq!(pdu_id, PduId::GetElementAttributes);
    }

    #[track_caller]
    fn expect_pos_notification(
        exec: &mut fasync::TestExecutor,
        proxy: &ControllerProxy,
        events: &mut ControllerEventStream,
        expected_pos: u32,
    ) {
        let event = exec
            .run_until_stalled(&mut events.next())
            .expect("expected OnNotification")
            .expect("event stream open")
            .expect("valid FIDL event");
        assert_matches!(
            event,
            ControllerEvent::OnNotification { notification, .. } if notification.pos == Some(expected_pos)
        );
        proxy.notify_notification_handled().expect("ack notification");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
    }

    #[track_caller]
    fn expect_no_fidl_notification(
        exec: &mut fasync::TestExecutor,
        events: &mut ControllerEventStream,
    ) {
        exec.run_until_stalled(&mut events.next()).expect_pending("expected no OnNotification");
    }

    fn advance_pos_registration(
        exec: &mut fasync::TestExecutor,
        avc_cmd_stream: &mut AvcCommandStream,
        in_flight: AvcCommand,
        expected_interval: u32,
        new_pos_ms: u32,
    ) -> AvcCommand {
        send_pos_notification(&in_flight, AvcResponseType::Changed, new_pos_ms);
        let (next_cmd, register) = expect_register_notification(exec, avc_cmd_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), expected_interval);
        send_pos_notification(&next_cmd, AvcResponseType::Interim, new_pos_ms);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        next_cmd
    }

    #[fuchsia::test]
    fn set_notification_filter_registers_requested_position_interval() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(10_000_000_000));

        let (peer, _remote_avc, mut avc_cmd_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(0x2),
            &[NotificationEventId::EventPlaybackPosChanged],
        );
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let _service_task = spawn_service(peer.get_controller(), server);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        proxy
            .set_notification_filter(Notifications::TRACK_POS, 5)
            .expect("set_notification_filter");
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), 5);

        // Clearing TRACK_POS unsubscribes so the peer stops re-registering after CHANGED.
        proxy
            .set_notification_filter(Notifications::empty(), 0)
            .expect("clear notification filter");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        send_pos_notification(&pos_cmd, AvcResponseType::Changed, 5_000);
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);
    }

    #[test_case(0, Some((0, 10_000)), 10_000, 0, true ; "zero interval always notifies")]
    #[test_case(0, Some((0, UNKNOWN_PLAYBACK_POSITION_MS)), UNKNOWN_PLAYBACK_POSITION_MS, 0, true ; "zero interval notifies duplicate sentinel")]
    #[test_case(5, None, 10_000, 0, true ; "no prior notification notifies immediately")]
    #[test_case(5, Some((0, 10_000)), 10_000, 4_999, false ; "elapsed just below interval suppressed")]
    #[test_case(5, Some((0, 10_000)), 10_000, 5_000, true ; "elapsed equal to interval notifies")]
    #[test_case(5, Some((0, 10_000)), 14_999, 1_000, false ; "forward seek just below threshold suppressed")]
    #[test_case(5, Some((0, 10_000)), 15_000, 1_000, true ; "forward seek at threshold notifies")]
    #[test_case(5, Some((0, 10_000)), 5_001, 1_000, false ; "backward seek just below threshold suppressed")]
    #[test_case(5, Some((0, 10_000)), 5_000, 1_000, true ; "backward seek at threshold notifies")]
    #[test_case(5, Some((0, 10_000)), UNKNOWN_PLAYBACK_POSITION_MS, 1_000, true ; "transition into unknown sentinel notifies immediately")]
    #[test_case(5, Some((0, UNKNOWN_PLAYBACK_POSITION_MS)), 500, 1_000, true ; "transition out of unknown sentinel notifies immediately")]
    #[test_case(5, Some((0, UNKNOWN_PLAYBACK_POSITION_MS)), UNKNOWN_PLAYBACK_POSITION_MS, 4_999, false ; "duplicate unknown sentinel within interval suppressed")]
    #[test_case(5, Some((0, UNKNOWN_PLAYBACK_POSITION_MS)), UNKNOWN_PLAYBACK_POSITION_MS, 5_000, true ; "duplicate unknown sentinel at interval notifies")]
    #[test_case(u32::MAX, Some((0, 0)), u32::MAX - 1, 1_000, false ; "max interval saturates seek threshold without overflow")]
    #[test_case(u32::MAX, Some((0, 0)), 0, i64::from(u32::MAX) * 1_000 - 1, false ; "max interval elapsed just below suppressed")]
    #[test_case(u32::MAX, Some((0, 0)), 0, i64::from(u32::MAX) * 1_000, true ; "max interval elapsed at boundary notifies")]
    #[test_case(u32::MAX, Some((0, 0)), UNKNOWN_PLAYBACK_POSITION_MS, 1_000, true ; "max interval still notifies transition into unknown sentinel")]
    #[fuchsia::test]
    fn should_notify_playback_pos_cases(
        interval_secs: u32,
        last_notified: Option<(i64, u32)>,
        pos: u32,
        now_ms: i64,
        expected: bool,
    ) {
        let base = fasync::MonotonicInstant::from_nanos(10_000_000_000);
        let last = last_notified.map(|(ms, p)| (base + zx::MonotonicDuration::from_millis(ms), p));
        let now = base + zx::MonotonicDuration::from_millis(now_ms);
        assert_eq!(should_notify_playback_pos(interval_secs, last, pos, now), expected);
    }

    #[fuchsia::test]
    fn playback_pos_throttling_and_reset_events() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(10_000_000_000));

        let (peer, _remote_avc, mut avc_cmd_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(0x2),
            &[
                NotificationEventId::EventPlaybackPosChanged,
                NotificationEventId::EventPlaybackStatusChanged,
                NotificationEventId::EventTrackChanged,
                NotificationEventId::EventAddressedPlayerChanged,
            ],
        );

        // Drain the three non-position notification registrations that start automatically.
        let mut other_cmds: HashMap<NotificationEventId, AvcCommand> = HashMap::new();
        for _ in 0..3 {
            let (cmd, register) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
            let _ = other_cmds.insert(*register.event_id(), cmd);
        }
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut fidl_events = proxy.take_event_stream();
        let _service_task = spawn_service(peer.get_controller(), server);

        proxy
            .set_notification_filter(Notifications::TRACK_POS, 5)
            .expect("set_notification_filter");
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), 5);

        // Initial INTERIM position is always delivered.
        send_pos_notification(&pos_cmd, AvcResponseType::Interim, 10_000);
        expect_pos_notification(&mut exec, &proxy, &mut fidl_events, 10_000);

        // Rapid update (< 5s elapsed and < 5000ms position delta) is suppressed.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
        let pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 5, 12_000);
        expect_no_fidl_notification(&mut exec, &mut fidl_events);

        // Once monotonic elapsed time reaches 5s (even with small position delta), deliver.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(3).after_now());
        let mut pos_cmd =
            Some(advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 5, 13_000));
        expect_pos_notification(&mut exec, &proxy, &mut fidl_events, 13_000);

        // TrackIdChanged, PlaybackStatusChanged, and AddressedPlayerChanged each reset throttle
        // state so the next small position update delivers immediately even when only TRACK_POS is
        // in the client filter.
        let mut assert_reset_event =
            |event_id: NotificationEventId, encoded_pkt: Vec<u8>, next_pos: u32| {
                exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
                let cmd = other_cmds.remove(&event_id).unwrap();
                cmd.send_response(AvcResponseType::Interim, &encoded_pkt[..]).unwrap();
                let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
                let in_flight = pos_cmd.take().unwrap();
                pos_cmd = Some(advance_pos_registration(
                    &mut exec,
                    &mut avc_cmd_stream,
                    in_flight,
                    5,
                    next_pos,
                ));
                expect_pos_notification(&mut exec, &proxy, &mut fidl_events, next_pos);
            };

        assert_reset_event(
            NotificationEventId::EventTrackChanged,
            TrackChangedNotificationResponse::new(2).encode_packet().unwrap(),
            13_100,
        );
        assert_reset_event(
            NotificationEventId::EventPlaybackStatusChanged,
            PlaybackStatusChangedNotificationResponse::new(PacketPlaybackStatus::Paused)
                .encode_packet()
                .unwrap(),
            13_200,
        );
        assert_reset_event(
            NotificationEventId::EventAddressedPlayerChanged,
            AddressedPlayerChangedNotificationResponse::new(2, 1).encode_packet().unwrap(),
            13_300,
        );
    }

    #[fuchsia::test]
    fn two_controller_services_coalesce_and_throttle_independently() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(10_000_000_000));

        let (peer, _remote_avc, mut avc_cmd_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(0x2),
            &[NotificationEventId::EventPlaybackPosChanged],
        );

        let (slow_proxy, slow_server) = create_proxy_and_stream::<ControllerMarker>();
        let mut slow_events = slow_proxy.take_event_stream();
        let _slow_task = spawn_service(peer.get_controller(), slow_server);

        let (fast_proxy, fast_server) = create_proxy_and_stream::<ControllerMarker>();
        let mut fast_events = fast_proxy.take_event_stream();
        let mut fast_task = spawn_service(peer.get_controller(), fast_server);

        // Slow client subscribes at 10s -> peer registers 10s.
        slow_proxy
            .set_notification_filter(Notifications::TRACK_POS, 10)
            .expect("slow set_notification_filter");
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), 10);

        // Fast client subscribes at 2s while 10s registration is in flight.
        fast_proxy
            .set_notification_filter(Notifications::TRACK_POS, 2)
            .expect("fast set_notification_filter");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        // Both clients receive the initial INTERIM position.
        send_pos_notification(&pos_cmd, AvcResponseType::Interim, 1_000);
        expect_pos_notification(&mut exec, &slow_proxy, &mut slow_events, 1_000);
        expect_pos_notification(&mut exec, &fast_proxy, &mut fast_events, 1_000);

        // Completing the in-flight registration re-registers at the coalesced 2s interval.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
        let mut pos_cmd =
            advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 2, 3_000);
        expect_pos_notification(&mut exec, &fast_proxy, &mut fast_events, 3_000);
        expect_no_fidl_notification(&mut exec, &mut slow_events);

        // Intermediate 2s updates go only to the fast client.
        for pos_ms in [5_000, 7_000, 9_000] {
            exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
            pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 2, pos_ms);
            expect_pos_notification(&mut exec, &fast_proxy, &mut fast_events, pos_ms);
            expect_no_fidl_notification(&mut exec, &mut slow_events);
        }

        // At +10s elapsed, both fast and slow clients receive the update.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
        pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 2, 11_000);
        expect_pos_notification(&mut exec, &fast_proxy, &mut fast_events, 11_000);
        expect_pos_notification(&mut exec, &slow_proxy, &mut slow_events, 11_000);

        // Closing the fast client tears down its ControllerService and drops its subscription, so
        // the next re-registration switches back to the slow client's 10s interval.
        drop(fast_events);
        drop(fast_proxy);
        exec.run_until_stalled(&mut fast_task).expect("fast service task should exit on close");

        exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
        let _pos_cmd =
            advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 10, 13_000);
        expect_no_fidl_notification(&mut exec, &mut slow_events);
    }

    #[fuchsia::test]
    fn set_notification_filter_syncs_live_cache_and_zero_interval_unthrottled() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(10_000_000_000));

        let (peer, _remote_avc, mut avc_cmd_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(0x2),
            &[NotificationEventId::EventPlaybackPosChanged],
        );

        let (client_a, server_a) = create_proxy_and_stream::<ControllerMarker>();
        let mut events_a = client_a.take_event_stream();
        let mut task_a = spawn_service(peer.get_controller(), server_a);

        // Client B connects before Client A subscribes, so Client B sees A's events in its local
        // cache even while Client B's notification filter is empty.
        let (client_b, server_b) = create_proxy_and_stream::<ControllerMarker>();
        let mut events_b = client_b.take_event_stream();
        let _task_b = spawn_service(peer.get_controller(), server_b);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Client A subscribes with interval 0 -> clamped to 1s on the wire, unthrottled locally.
        client_a
            .set_notification_filter(Notifications::TRACK_POS, 0)
            .expect("client_a set_notification_filter");
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), 1);

        send_pos_notification(&pos_cmd, AvcResponseType::Interim, 5_000);
        expect_pos_notification(&mut exec, &client_a, &mut events_a, 5_000);
        expect_no_fidl_notification(&mut exec, &mut events_b);

        // With interval 0, a small sub-second update is delivered immediately to Client A.
        let pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 1, 5_200);
        expect_pos_notification(&mut exec, &client_a, &mut events_a, 5_200);

        // Client C joins while Client A is still active and gets the live cached position (5_200),
        // which also initializes Client C's throttle window.
        let (client_c, server_c) = create_proxy_and_stream::<ControllerMarker>();
        let mut events_c = client_c.take_event_stream();
        let mut task_c = spawn_service(peer.get_controller(), server_c);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        client_c
            .set_notification_filter(Notifications::TRACK_POS, 5)
            .expect("client_c set_notification_filter");
        expect_pos_notification(&mut exec, &client_c, &mut events_c, 5_200);

        // Rapid update right after cached delivery is suppressed for Client C (5s interval).
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
        let pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 1, 5_400);
        expect_pos_notification(&mut exec, &client_a, &mut events_a, 5_400);
        expect_no_fidl_notification(&mut exec, &mut events_c);

        // Drop both active subscribers (A and C) -> peer clears cached playback position and parks
        // after CHANGED.
        drop(events_a);
        drop(client_a);
        drop(events_c);
        drop(client_c);
        exec.run_until_stalled(&mut task_a).expect("task_a should exit");
        exec.run_until_stalled(&mut task_c).expect("task_c should exit");
        send_pos_notification(&pos_cmd, AvcResponseType::Changed, 5_600);
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        // Client B now subscribes: its local notification_state.pos must sync from the cleared
        // peer cache (None) rather than delivering the stale 5_400 from earlier.
        client_b
            .set_notification_filter(Notifications::TRACK_POS, 5)
            .expect("client_b set_notification_filter");
        let (pos_cmd_b, register_b) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
        assert_eq!(register_b.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register_b.playback_interval(), 5);

        // If a cached OnNotification frame was emitted due to earlier events, its pos must be None.
        if let std::task::Poll::Ready(Some(Ok(ControllerEvent::OnNotification {
            notification,
            ..
        }))) = exec.run_until_stalled(&mut events_b.next())
        {
            assert_eq!(notification.pos, None);
            client_b.notify_notification_handled().expect("ack cache frame");
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        }

        // Fresh INTERIM arrives and is delivered immediately to Client B.
        send_pos_notification(&pos_cmd_b, AvcResponseType::Interim, 9_000);
        expect_pos_notification(&mut exec, &client_b, &mut events_b, 9_000);
    }

    #[fuchsia::test]
    fn set_notification_filter_updates_interval_in_place() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(10_000_000_000));

        let (peer, _remote_avc, mut avc_cmd_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(0x2),
            &[NotificationEventId::EventPlaybackPosChanged],
        );

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut fidl_events = proxy.take_event_stream();
        let _service_task = spawn_service(peer.get_controller(), server);

        // Initial subscription at 10s.
        proxy
            .set_notification_filter(Notifications::TRACK_POS, 10)
            .expect("initial set_notification_filter");
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_cmd_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), 10);

        send_pos_notification(&pos_cmd, AvcResponseType::Interim, 10_000);
        expect_pos_notification(&mut exec, &proxy, &mut fidl_events, 10_000);

        // Update within the 10s window is suppressed (while updating cached position to 12_000).
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
        let pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 10, 12_000);
        expect_no_fidl_notification(&mut exec, &mut fidl_events);

        // Update the existing TRACK_POS subscription in place to 3s: delivers the cached position
        // immediately, resets the throttle window, and does not send a concurrent registration.
        proxy
            .set_notification_filter(Notifications::TRACK_POS, 3)
            .expect("update set_notification_filter to 3s");
        expect_pos_notification(&mut exec, &proxy, &mut fidl_events, 12_000);
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        // Next CHANGED re-registers with 3s; an update at +1s is suppressed under the new 3s
        // throttle window.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
        let pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 3, 13_000);
        expect_no_fidl_notification(&mut exec, &mut fidl_events);

        // At +3s since the in-place update, the position update is delivered.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
        let pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 3, 14_000);
        expect_pos_notification(&mut exec, &proxy, &mut fidl_events, 14_000);

        // Update the existing TRACK_POS subscription in place to a larger 8s interval.
        proxy
            .set_notification_filter(Notifications::TRACK_POS, 8)
            .expect("update set_notification_filter to 8s");
        expect_pos_notification(&mut exec, &proxy, &mut fidl_events, 14_000);
        expect_no_avc_command(&mut exec, &mut avc_cmd_stream);

        // Next CHANGED re-registers with 8s; an update at +3s is now suppressed under the 8s
        // throttle window.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(3).after_now());
        let pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 8, 17_000);
        expect_no_fidl_notification(&mut exec, &mut fidl_events);

        // At +8s since the in-place update, the position update is delivered.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(5).after_now());
        let _pos_cmd = advance_pos_registration(&mut exec, &mut avc_cmd_stream, pos_cmd, 8, 18_000);
        expect_pos_notification(&mut exec, &proxy, &mut fidl_events, 18_000);
    }

    #[fuchsia::test]
    fn peer_error_to_controller_error() {
        assert_eq!(
            ControllerError::from(PeerError::PacketError(crate::packets::Error::InvalidMessage)),
            ControllerError::PacketEncoding
        );
        assert_eq!(
            ControllerError::from(PeerError::AvctpError(bt_avctp::Error::Timeout)),
            ControllerError::TimedOut
        );
        assert_eq!(
            ControllerError::from(PeerError::AvctpError(bt_avctp::Error::PeerDisconnected)),
            ControllerError::RemoteNotConnected
        );
        assert_eq!(
            ControllerError::from(PeerError::AvctpError(bt_avctp::Error::PeerWrite(
                zx::Status::PEER_CLOSED
            ))),
            ControllerError::RemoteNotConnected
        );
        assert_eq!(
            ControllerError::from(PeerError::AvctpError(bt_avctp::Error::PeerWrite(
                zx::Status::SHOULD_WAIT
            ))),
            ControllerError::ProtocolError
        );
        assert_eq!(
            ControllerError::from(PeerError::AvctpError(bt_avctp::Error::InvalidHeader)),
            ControllerError::ProtocolError
        );
        assert_eq!(
            ControllerError::from(PeerError::RemoteNotFound),
            ControllerError::RemoteNotConnected
        );
        assert_eq!(
            ControllerError::from(PeerError::CommandNotSupported),
            ControllerError::CommandNotImplemented
        );
        assert_eq!(
            ControllerError::from(PeerError::CommandFailed),
            ControllerError::CommandRejected
        );
        assert_eq!(
            ControllerError::from(PeerError::ConnectionFailure(anyhow::format_err!(
                "connect failed"
            ))),
            ControllerError::ConnectionError
        );
        assert_eq!(
            ControllerError::from(PeerError::UnexpectedResponse),
            ControllerError::UnexpectedResponse
        );
        assert_eq!(ControllerError::from(PeerError::TargetBound), ControllerError::UnknownFailure);
        assert_eq!(
            ControllerError::from(PeerError::GenericError(anyhow::format_err!("other"))),
            ControllerError::UnknownFailure
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn send_command_passthrough_responses(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        let (proxy, server) = create_proxy_and_stream::<ControllerMarker>();
        let mut client = ControllerService::new(controller, server);
        let mut run_fut = pin!(client.run());
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");

        let play_keycode = AvcPanelCommand::Play.into_primitive();

        // Accepted key press sends key release; accepted key release returns Ok(()).
        {
            let mut request_fut = proxy.send_command(AvcPanelCommand::Play);
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let press = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(press.avc_header().op_code(), &AvcOpCode::Passthrough);
            assert_eq!(press.body(), &[play_keycode, 0x00]);
            press.send_response(AvcResponseType::Accepted, &[]).expect("send press response");

            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("waiting for release");

            let release = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(release.avc_header().op_code(), &AvcOpCode::Passthrough);
            assert_eq!(release.body(), &[play_keycode | 0x80, 0x00]);
            release.send_response(AvcResponseType::Accepted, &[]).expect("send release response");

            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            assert_matches!(
                exec.run_until_stalled(&mut request_fut).expect("request ready"),
                Ok(Ok(()))
            );
        }

        // Error response on key release after accepted key press returns the mapped error.
        {
            let mut request_fut = proxy.send_command(AvcPanelCommand::Play);
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let press = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(press.body(), &[play_keycode, 0x00]);
            press.send_response(AvcResponseType::Accepted, &[]).expect("send press response");

            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("waiting for release");

            let release = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(release.body(), &[play_keycode | 0x80, 0x00]);
            release.send_response(AvcResponseType::Rejected, &[]).expect("send release response");

            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            assert_matches!(
                exec.run_until_stalled(&mut request_fut).expect("request ready"),
                Ok(Err(ControllerError::CommandRejected))
            );
        }

        // Error responses on key press skip key release and return the mapped ControllerError.
        for (response_type, expected_err) in [
            (AvcResponseType::NotImplemented, ControllerError::CommandNotImplemented),
            (AvcResponseType::Rejected, ControllerError::CommandRejected),
            (AvcResponseType::ImplementedStable, ControllerError::UnexpectedResponse),
        ] {
            let mut request_fut = proxy.send_command(AvcPanelCommand::Play);
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let press = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(press.body(), &[play_keycode, 0x00]);
            press.send_response(response_type, &[]).expect("send press response");

            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            assert_matches!(
                exec.run_until_stalled(&mut request_fut).expect("request ready"),
                Ok(Err(err)) if err == expected_err
            );
            exec.run_until_stalled(&mut avc_cmd_stream.try_next())
                .expect_pending("key release should not be sent after key press error");
        }

        // Timeout on key press skips key release and returns ControllerError::TimedOut.
        {
            let mut request_fut = proxy.send_command(AvcPanelCommand::Play);
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let press = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(press.body(), &[play_keycode, 0x00]);

            exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
            let _ = exec.wake_expired_timers();
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            assert_matches!(
                exec.run_until_stalled(&mut request_fut).expect("request ready"),
                Ok(Err(ControllerError::TimedOut))
            );
            exec.run_until_stalled(&mut avc_cmd_stream.try_next())
                .expect_pending("key release should not be sent after timeout");
        }

        // Peer disconnect during key press returns ControllerError::RemoteNotConnected.
        {
            let mut request_fut = proxy.send_command(AvcPanelCommand::Play);
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let press = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(press.body(), &[play_keycode, 0x00]);

            drop(press);
            drop(avc_cmd_stream);
            drop(remote_avc_peer);
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            assert_matches!(
                exec.run_until_stalled(&mut request_fut).expect("request ready"),
                Ok(Err(ControllerError::RemoteNotConnected))
            );
        }
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn ext_client_send_raw_vendor_dependent_command_types(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        let (proxy, server) = create_proxy_and_stream::<ControllerExtMarker>();
        let mut client = ControllerExtService { controller, fidl_stream: server };
        let run_fut = client.run();
        let mut run_fut = pin!(run_fut);
        exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");

        let cases = [
            (
                AvcCommandType::Status,
                bt_avctp::AvcCommandType::Status,
                AvcResponseType::ImplementedStable,
                PduId::GetPlayStatus,
                &[][..],
                &[0x01, 0x02, 0x03][..],
            ),
            (
                AvcCommandType::Notify,
                bt_avctp::AvcCommandType::Notify,
                AvcResponseType::Interim,
                PduId::RegisterNotification,
                &[0x01, 0x00, 0x00, 0x00, 0x00][..],
                &[0x01, 0x01][..],
            ),
        ];

        for (fidl_type, wire_type, response_type, pdu_id, payload, response_payload) in cases {
            let mut request_fut =
                proxy.send_raw_vendor_dependent_command(fidl_type, u8::from(&pdu_id), payload);
            exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");
            exec.run_until_stalled(&mut request_fut).expect_pending("should be pending");

            let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(command.avc_header().packet_type(), AvcPacketType::Command(wire_type));
            let (received_pdu_id, received_body) =
                decode_avc_vendor_command(&command).expect("valid vendor command");
            assert_eq!(received_pdu_id, pdu_id);
            assert_eq!(received_body, payload);

            let resp_packet = RawVendorDependentPacket::new(wire_type, pdu_id, response_payload)
                .encode_packet()
                .expect("encode response");
            command.send_response(response_type, &resp_packet[..]).expect("send response");

            exec.run_until_stalled(&mut run_fut).expect_pending("should still be running");
            let result = exec
                .run_until_stalled(&mut request_fut)
                .expect("request should resolve")
                .expect("FIDL call should succeed");
            assert_eq!(result, Ok(response_payload.to_vec()));
        }
    }
}
