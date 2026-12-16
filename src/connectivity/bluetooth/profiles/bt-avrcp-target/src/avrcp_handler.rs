// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::anyhow;
use fidl::endpoints::create_request_stream;
use fidl_fuchsia_bluetooth_avrcp::{
    PeerManagerMarker, PeerManagerProxy, TargetAvcError, TargetHandlerMarker, TargetHandlerRequest,
    TargetHandlerRequestStream, TargetPassthroughError,
};
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_inspect::{self as inspect, NumericProperty, Property};
use fuchsia_inspect_contrib::nodes::{BoundedListNode, NodeTimeExt};
use fuchsia_inspect_derive::{AttachError, Inspect};
use futures::{FutureExt, StreamExt, future};
use log::{trace, warn};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Debug;
use std::pin::pin;
use std::sync::Arc;

use crate::media::media_sessions::{MediaSessions, NotificationRegistration};

/// Maximum number of recent control/state-changing commands retained in Inspect.
const MAX_RECENT_COMMANDS: usize = 10;

/// Inspect state for the AVRCP `TargetHandler` FIDL server.
#[derive(Debug)]
pub(crate) struct AvrcpHandlerInspect {
    inspect_node: inspect::Node,
    registered: inspect::BoolProperty,
    requests_received: inspect::UintProperty,
    rejected_requests: inspect::UintProperty,
    fidl_errors: inspect::UintProperty,
    requests_node: inspect::Node,
    request_counts: HashMap<&'static str, inspect::UintProperty>,
    recent_commands: BoundedListNode,
}

impl Default for AvrcpHandlerInspect {
    fn default() -> Self {
        Self {
            inspect_node: inspect::Node::default(),
            registered: inspect::BoolProperty::default(),
            requests_received: inspect::UintProperty::default(),
            rejected_requests: inspect::UintProperty::default(),
            fidl_errors: inspect::UintProperty::default(),
            requests_node: inspect::Node::default(),
            request_counts: HashMap::new(),
            recent_commands: BoundedListNode::new(inspect::Node::default(), MAX_RECENT_COMMANDS),
        }
    }
}

impl Inspect for &mut AvrcpHandlerInspect {
    fn iattach(self, parent: &inspect::Node, name: impl AsRef<str>) -> Result<(), AttachError> {
        self.inspect_node = parent.create_child(name.as_ref());
        self.registered = self.inspect_node.create_bool("registered", false);
        self.requests_received = self.inspect_node.create_uint("requests_received", 0);
        self.rejected_requests = self.inspect_node.create_uint("rejected_requests", 0);
        self.fidl_errors = self.inspect_node.create_uint("fidl_errors", 0);
        self.requests_node = self.inspect_node.create_child("requests");
        self.request_counts.clear();
        self.recent_commands = BoundedListNode::new(
            self.inspect_node.create_child("recent_commands"),
            MAX_RECENT_COMMANDS,
        );
        Ok(())
    }
}

impl AvrcpHandlerInspect {
    fn set_registered(&self, registered: bool) {
        self.registered.set(registered);
    }

    fn record_request(&mut self, method_name: &'static str) {
        let _ = self.requests_received.add(1);
        let count = self
            .request_counts
            .entry(method_name)
            .or_insert_with(|| self.requests_node.create_uint(method_name, 0));
        let _ = count.add(1);
    }

    fn record_rejected(&self) {
        let _ = self.rejected_requests.add(1);
    }

    fn record_fidl_error(&self) {
        let _ = self.fidl_errors.add(1);
    }

    fn record_recent_command<T, E: Debug>(
        &mut self,
        request: &str,
        result: &Result<T, E>,
        record_fields: impl FnOnce(&inspect::Node),
    ) {
        let outcome: Cow<'static, str> = match result {
            Ok(_) => Cow::Borrowed("ok"),
            Err(err) => {
                self.record_rejected();
                Cow::Owned(format!("{err:?}"))
            }
        };
        let _ = self.recent_commands.add_entry(|node| {
            let _ = NodeTimeExt::<zx::BootTimeline>::record_time(node, "@time");
            node.record_string("request", request);
            record_fields(node);
            node.record_string("outcome", outcome.as_ref());
        });
    }
}

/// Fulfills an AVRCP Target request.
async fn handle_target_request(
    request: TargetHandlerRequest,
    media_sessions: Arc<MediaSessions>,
    inspect: &mut AvrcpHandlerInspect,
) -> Result<(), fidl::Error> {
    let method_name = request.method_name();
    trace!(request = method_name; "Received target request");
    inspect.record_request(method_name);
    match request {
        TargetHandlerRequest::GetEventsSupported { responder } => {
            // Send a static response of TG supported events.
            responder.send(Ok(media_sessions.get_supported_notification_events()))?;
        }
        TargetHandlerRequest::GetPlayStatus { responder } => {
            if let Ok(state) = media_sessions.get_active_session() {
                responder.send(Ok(&state.session_info().get_play_status().into()))?;
            } else {
                inspect.record_rejected();
                responder.send(Err(TargetAvcError::RejectedNoAvailablePlayers))?;
            }
        }
        TargetHandlerRequest::GetMediaAttributes { responder } => {
            if let Ok(state) = media_sessions.get_active_session() {
                responder.send(Ok(&state.session_info().get_media_info().clone().into()))?;
            } else {
                inspect.record_rejected();
                responder.send(Err(TargetAvcError::RejectedNoAvailablePlayers))?;
            }
        }
        TargetHandlerRequest::SendCommand { command, pressed, responder } => {
            let result = if let Ok(state) = media_sessions.get_active_session() {
                state.handle_avc_passthrough_command(command, pressed).await
            } else {
                Err(TargetPassthroughError::CommandRejected)
            };
            inspect.record_recent_command("send_command", &result, |node| {
                node.record_string("command", format!("{command:?}"));
                node.record_bool("pressed", pressed);
            });
            responder.send(result)?;
        }
        TargetHandlerRequest::ListPlayerApplicationSettingAttributes { responder } => {
            // Send back the static list of Media supported PlayerApplicationSettingAttributes.
            if let Ok(state) = media_sessions.get_active_session() {
                responder.send(Ok(state.get_supported_player_application_setting_attributes()))?;
            } else {
                inspect.record_rejected();
                responder.send(Err(TargetAvcError::RejectedNoAvailablePlayers))?;
            }
        }
        TargetHandlerRequest::GetPlayerApplicationSettings { attribute_ids, responder } => {
            if let Ok(state) = media_sessions.get_active_session() {
                let result = state.session_info().get_player_application_settings(attribute_ids);
                if result.is_err() {
                    inspect.record_rejected();
                }
                responder.send(result.map(Into::into).as_ref().map_err(|e| *e))?;
            } else {
                inspect.record_rejected();
                responder.send(Err(TargetAvcError::RejectedNoAvailablePlayers))?;
            }
        }
        TargetHandlerRequest::SetPlayerApplicationSettings { requested_settings, responder } => {
            let result = if let Ok(state) = media_sessions.get_active_session() {
                state
                    .handle_set_player_application_settings(requested_settings.clone().into())
                    .await
            } else {
                Err(TargetAvcError::RejectedNoAvailablePlayers)
            };
            inspect.record_recent_command("set_player_application_settings", &result, |node| {
                if let Some(equalizer) = requested_settings.equalizer {
                    node.record_string("equalizer", format!("{equalizer:?}"));
                }
                if let Some(repeat) = requested_settings.repeat_status_mode {
                    node.record_string("repeat_status_mode", format!("{repeat:?}"));
                }
                if let Some(shuffle) = requested_settings.shuffle_mode {
                    node.record_string("shuffle_mode", format!("{shuffle:?}"));
                }
                if let Some(scan_mode) = requested_settings.scan_mode {
                    node.record_string("scan_mode", format!("{scan_mode:?}"));
                }
            });
            responder.send(result.map(Into::into).as_ref().map_err(|e| *e))?;
        }
        TargetHandlerRequest::GetNotification { event_id, responder } => {
            if let Ok(state) = media_sessions.get_active_session() {
                let result = state.session_info().get_notification_value(&event_id).map(Into::into);
                if result.is_err() {
                    inspect.record_rejected();
                }
                responder.send(result.as_ref().map_err(|e| *e))?;
            } else {
                inspect.record_rejected();
                responder.send(Err(TargetAvcError::RejectedNoAvailablePlayers))?;
            }
        }
        TargetHandlerRequest::WatchNotification {
            event_id,
            current,
            pos_change_interval,
            responder,
        } => {
            // Add the notification responder to our notifications map.
            // A FIDL response will be sent when the notification specified by `event_id` is triggered.
            match media_sessions.register_notification(
                event_id,
                current.into(),
                pos_change_interval,
                responder,
            )? {
                NotificationRegistration::Accepted => {}
                NotificationRegistration::Rejected => inspect.record_rejected(),
            }
        }
        TargetHandlerRequest::SetAddressedPlayer { player_id, responder } => {
            let response = media_sessions.set_addressed_player(player_id);
            inspect.record_recent_command("set_addressed_player", &response, |node| {
                node.record_uint("player_id", u64::from(player_id.id));
            });
            responder.send(response)?;
        }
        TargetHandlerRequest::GetMediaPlayerItems { responder } => {
            let response = media_sessions.get_media_player_items();
            if response.is_err() {
                inspect.record_rejected();
            }
            responder.send(response.as_deref().map_err(|e| *e))?;
        }
    }

    Ok(())
}

/// Process incoming TargetHandler requests and drive the next notification deadline timer.
pub(crate) async fn handle_target_requests(
    mut target_request_stream: TargetHandlerRequestStream,
    media_sessions: Arc<MediaSessions>,
    inspect: &mut AvrcpHandlerInspect,
) -> Result<(), anyhow::Error> {
    // Only `handle_target_request` inserts notification deadlines. Media session and battery
    // updates can only delay or clear `desired_deadline`, so at most one stale timer stays armed
    // until the next request, its expiry (which calls `update_notification_responders` and
    // re-arms if needed), stream close, or future drop.
    let mut next_timeout = pin!(future::Fuse::terminated());
    let mut current_deadline: Option<fasync::MonotonicInstant> = None;
    loop {
        let desired_deadline = media_sessions.next_notification_deadline();
        if desired_deadline != current_deadline {
            current_deadline = desired_deadline;
            next_timeout.set(match desired_deadline {
                Some(deadline) => fasync::Timer::new(deadline).fuse(),
                None => future::Fuse::terminated(),
            });
        }

        futures::select! {
            req = target_request_stream.next() => {
                let Some(req) = req.transpose()? else {
                    return Err(anyhow!("AVRCP TargetHandler dropped."));
                };
                if let Err(e) = handle_target_request(req, media_sessions.clone(), inspect).await {
                    inspect.record_fidl_error();
                    warn!("Error handling request: {:?}", e);
                }
            }
            () = next_timeout => {
                current_deadline = None;
                media_sessions.update_notification_responders();
            }
        }
    }
}

/// Register a `TargetHandler` with `avrcp_svc` and handle incoming requests until the stream
/// closes.
async fn register_and_handle_target_requests(
    avrcp_svc: PeerManagerProxy,
    media_sessions: Arc<MediaSessions>,
    inspect: &mut AvrcpHandlerInspect,
) -> Result<(), anyhow::Error> {
    let (target_client, request_stream) = create_request_stream::<TargetHandlerMarker>();
    if let Err(e) = avrcp_svc.register_target_handler(target_client).await? {
        return Err(anyhow!("Error registering target handler: {:?}", e));
    }
    trace!("Registered the Target handler");
    inspect.set_registered(true);
    let result = handle_target_requests(request_stream, media_sessions, inspect).await;
    inspect.set_registered(false);
    result
}

/// Set up the AVRCP Service and register the target handler.
/// Spin up task for handling incoming TargetHandler requests.
pub(crate) async fn process_avrcp_requests(
    media_sessions: Arc<MediaSessions>,
    inspect: &mut AvrcpHandlerInspect,
) -> Result<(), anyhow::Error> {
    // Register this target handler with the AVRCP component.
    let avrcp_svc = connect_to_protocol::<PeerManagerMarker>()
        .expect("Failed to connect to Bluetooth AVRCP interface");
    register_and_handle_target_requests(avrcp_svc, media_sessions, inspect).await
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::media::media_state::MEDIA_SESSION_ADDRESSED_PLAYER_ID;
    use crate::media::media_state::tests::create_player_status;
    use crate::types::MAX_NOTIFICATION_EVENT_QUEUE_SIZE;
    use assert_matches::assert_matches;
    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_bluetooth_avrcp::{
        AddressedPlayerId, AvcPanelCommand, Equalizer, Notification, NotificationEvent,
        PeerManagerRequest, PlaybackStatus, PlayerApplicationSettings, RepeatStatusMode, ScanMode,
        ShuffleMode,
    };
    use fidl_fuchsia_media as fidl_media_types;
    use fidl_fuchsia_media_sessions2::{
        DiscoveryMarker, PlayerState, PlayerStatus, SessionInfoDelta, SessionsWatcherMarker,
    };
    use fuchsia_inspect::Inspector;
    use fuchsia_inspect_derive::WithInspect;
    use futures::task::Poll;

    #[fuchsia::test]
    fn inspect_registration_lifecycle() {
        let mut exec = fasync::TestExecutor::new();
        let inspector = Inspector::default();
        let media_sessions = Arc::new(MediaSessions::create());
        let mut inspect = AvrcpHandlerInspect::default()
            .with_inspect(inspector.root(), "avrcp_handler")
            .expect("attach inspect");

        assert_data_tree!(@executor exec, inspector, root: {
            avrcp_handler: {
                registered: false,
                requests_received: 0u64,
                rejected_requests: 0u64,
                fidl_errors: 0u64,
                requests: {},
                recent_commands: {},
            }
        });

        let (peer_mgr_proxy, mut peer_mgr_stream) = create_proxy_and_stream::<PeerManagerMarker>();
        let mut handler_fut =
            pin!(register_and_handle_target_requests(peer_mgr_proxy, media_sessions, &mut inspect));
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);

        let target_proxy = match exec.run_until_stalled(&mut peer_mgr_stream.next()) {
            Poll::Ready(Some(Ok(PeerManagerRequest::RegisterTargetHandler {
                handler,
                responder,
            }))) => {
                responder.send(Ok(())).expect("respond ok");
                handler.into_proxy()
            }
            other => panic!("Expected RegisterTargetHandler, got {other:?}"),
        };
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);

        assert_data_tree!(@executor exec, inspector, root: {
            avrcp_handler: contains {
                registered: true,
            }
        });

        // Dropping the client closes TargetHandler stream and flips registered back to false.
        drop(target_proxy);
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Ready(Err(_)));

        assert_data_tree!(@executor exec, inspector, root: {
            avrcp_handler: contains {
                registered: false,
            }
        });
    }

    #[fuchsia::test]
    fn inspect_registration_failure_leaves_registered_false() {
        let mut exec = fasync::TestExecutor::new();
        let inspector = Inspector::default();
        let media_sessions = Arc::new(MediaSessions::create());
        let mut inspect = AvrcpHandlerInspect::default()
            .with_inspect(inspector.root(), "avrcp_handler")
            .expect("attach inspect");

        let (peer_mgr_proxy, mut peer_mgr_stream) = create_proxy_and_stream::<PeerManagerMarker>();
        let mut handler_fut =
            pin!(register_and_handle_target_requests(peer_mgr_proxy, media_sessions, &mut inspect));
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);

        match exec.run_until_stalled(&mut peer_mgr_stream.next()) {
            Poll::Ready(Some(Ok(PeerManagerRequest::RegisterTargetHandler {
                responder, ..
            }))) => {
                responder.send(Err(zx::Status::ALREADY_BOUND.into_raw())).expect("respond err");
            }
            other => panic!("Expected RegisterTargetHandler, got {other:?}"),
        }
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Ready(Err(_)));

        assert_data_tree!(@executor exec, inspector, root: {
            avrcp_handler: {
                registered: false,
                requests_received: 0u64,
                rejected_requests: 0u64,
                fidl_errors: 0u64,
                requests: {},
                recent_commands: {},
            }
        });
    }

    #[fuchsia::test]
    fn inspect_request_counts_and_recent_commands() {
        let mut exec = fasync::TestExecutor::new();
        let inspector = Inspector::default();
        let media_sessions = Arc::new(MediaSessions::create());
        let mut inspect = AvrcpHandlerInspect::default()
            .with_inspect(inspector.root(), "avrcp_handler")
            .expect("attach inspect");

        let (target_proxy, target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let mut handler_fut =
            pin!(handle_target_requests(target_stream, media_sessions.clone(), &mut inspect));
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);

        // No active session yet: these requests should increment rejected_requests.
        let mut events_fut = pin!(target_proxy.get_events_supported());
        let mut play_status_fut = pin!(target_proxy.get_play_status());
        let mut watch_fut = pin!(target_proxy.watch_notification(
            NotificationEvent::PlaybackStatusChanged,
            &Notification::default(),
            0,
        ));
        let mut send_cmd_fut = pin!(target_proxy.send_command(AvcPanelCommand::Play, false));
        let mut set_player_fut =
            pin!(target_proxy.set_addressed_player(&AddressedPlayerId { id: 99 }));
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut events_fut), Poll::Ready(Ok(Ok(_))));
        assert_matches!(
            exec.run_until_stalled(&mut play_status_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedNoAvailablePlayers)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut watch_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedNoAvailablePlayers)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut send_cmd_fut),
            Poll::Ready(Ok(Err(TargetPassthroughError::CommandRejected)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut set_player_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedNoAvailablePlayers)))
        );

        // Add an active session via SessionsWatcher so subsequent commands run against a session.
        // Keep the Discovery request stream alive so `SessionControlProxy` stays open.
        let (discovery, _discovery_stream) = create_proxy_and_stream::<DiscoveryMarker>();
        let (watcher_proxy, watcher_stream) = create_proxy_and_stream::<SessionsWatcherMarker>();
        let mut watch_media_fut =
            pin!(media_sessions.watch_media_sessions(discovery, watcher_stream));
        assert_matches!(exec.run_until_stalled(&mut watch_media_fut), Poll::Pending);
        let mut update_fut = pin!(watcher_proxy.session_updated(1, &SessionInfoDelta::default()));
        assert_matches!(exec.run_until_stalled(&mut update_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_media_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut update_fut), Poll::Ready(Ok(())));

        // Accepted active-session commands.
        let mut set_pas_fut =
            pin!(target_proxy.set_player_application_settings(&PlayerApplicationSettings {
                repeat_status_mode: Some(RepeatStatusMode::AllTrackRepeat),
                shuffle_mode: Some(ShuffleMode::AllTrackShuffle),
                ..Default::default()
            },));
        let mut set_player_ok_fut =
            pin!(target_proxy.set_addressed_player(&AddressedPlayerId {
                id: MEDIA_SESSION_ADDRESSED_PLAYER_ID
            }));

        // Active-session WatchNotification outcomes (2 accepted, 2 rejected).
        let mut watch_playback_fut = pin!(target_proxy.watch_notification(
            NotificationEvent::PlaybackStatusChanged,
            &Notification { status: Some(PlaybackStatus::Stopped), ..Default::default() },
            0,
        ));
        let mut watch_addressed_fut = pin!(target_proxy.watch_notification(
            NotificationEvent::AddressedPlayerChanged,
            &Notification::default(),
            0,
        ));
        let mut watch_unsupported_fut = pin!(target_proxy.watch_notification(
            NotificationEvent::SystemStatusChanged,
            &Notification::default(),
            0,
        ));
        let mut watch_pos_zero_fut = pin!(target_proxy.watch_notification(
            NotificationEvent::TrackPosChanged,
            &Notification::default(),
            0,
        ));

        // Active-session command rejections (3 rejected, all recorded in recent_commands).
        let mut send_unsupported_fut = pin!(target_proxy.send_command(AvcPanelCommand::List, true));
        let mut set_pas_unsupported_fut =
            pin!(target_proxy.set_player_application_settings(&PlayerApplicationSettings {
                equalizer: Some(Equalizer::On),
                scan_mode: Some(ScanMode::AllTrackScan),
                ..Default::default()
            },));
        let mut set_player_bad_fut =
            pin!(target_proxy.set_addressed_player(&AddressedPlayerId { id: 42 }));

        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut set_pas_fut), Poll::Ready(Ok(Ok(_))));
        assert_matches!(exec.run_until_stalled(&mut set_player_ok_fut), Poll::Ready(Ok(Ok(()))));
        assert_matches!(exec.run_until_stalled(&mut watch_playback_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_addressed_fut), Poll::Pending);
        assert_matches!(
            exec.run_until_stalled(&mut watch_unsupported_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedInvalidParameter)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut watch_pos_zero_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedInvalidParameter)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut send_unsupported_fut),
            Poll::Ready(Ok(Err(TargetPassthroughError::CommandNotImplemented)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut set_pas_unsupported_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedInvalidParameter)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut set_player_bad_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedInvalidPlayerId)))
        );

        assert_data_tree!(@executor exec, inspector, root: {
            avrcp_handler: {
                registered: false,
                requests_received: 14u64,
                rejected_requests: 9u64,
                fidl_errors: 0u64,
                requests: {
                    get_events_supported: 1u64,
                    get_play_status: 1u64,
                    watch_notification: 5u64,
                    send_command: 2u64,
                    set_addressed_player: 3u64,
                    set_player_application_settings: 2u64,
                },
                recent_commands: {
                    "0": {
                        "@time": AnyProperty,
                        request: "send_command",
                        command: "Play",
                        pressed: false,
                        outcome: "CommandRejected",
                    },
                    "1": {
                        "@time": AnyProperty,
                        request: "set_addressed_player",
                        player_id: 99u64,
                        outcome: "RejectedNoAvailablePlayers",
                    },
                    "2": {
                        "@time": AnyProperty,
                        request: "set_player_application_settings",
                        repeat_status_mode: "AllTrackRepeat",
                        shuffle_mode: "AllTrackShuffle",
                        outcome: "ok",
                    },
                    "3": {
                        "@time": AnyProperty,
                        request: "set_addressed_player",
                        player_id: u64::from(MEDIA_SESSION_ADDRESSED_PLAYER_ID),
                        outcome: "ok",
                    },
                    "4": {
                        "@time": AnyProperty,
                        request: "send_command",
                        command: "List",
                        pressed: true,
                        outcome: "CommandNotImplemented",
                    },
                    "5": {
                        "@time": AnyProperty,
                        request: "set_player_application_settings",
                        equalizer: "On",
                        scan_mode: "AllTrackScan",
                        outcome: "RejectedInvalidParameter",
                    },
                    "6": {
                        "@time": AnyProperty,
                        request: "set_addressed_player",
                        player_id: 42u64,
                        outcome: "RejectedInvalidPlayerId",
                    },
                },
            }
        });
    }

    #[fuchsia::test]
    fn inspect_recent_commands_is_bounded() {
        let mut exec = fasync::TestExecutor::new();
        let inspector = Inspector::default();
        let media_sessions = Arc::new(MediaSessions::create());
        let mut inspect = AvrcpHandlerInspect::default()
            .with_inspect(inspector.root(), "avrcp_handler")
            .expect("attach inspect");

        // Keep the Discovery request stream alive so `SessionControlProxy` stays open.
        let (discovery, _discovery_stream) = create_proxy_and_stream::<DiscoveryMarker>();
        let (watcher_proxy, watcher_stream) = create_proxy_and_stream::<SessionsWatcherMarker>();
        let mut watch_media_fut =
            pin!(media_sessions.watch_media_sessions(discovery, watcher_stream));
        assert_matches!(exec.run_until_stalled(&mut watch_media_fut), Poll::Pending);
        let mut update_fut = pin!(watcher_proxy.session_updated(1, &SessionInfoDelta::default()));
        assert_matches!(exec.run_until_stalled(&mut update_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut watch_media_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut update_fut), Poll::Ready(Ok(())));

        let (target_proxy, target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let mut handler_fut =
            pin!(handle_target_requests(target_stream, media_sessions.clone(), &mut inspect));
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);

        // Send more than `MAX_RECENT_COMMANDS` state-changing commands interleaved with status
        // polling. Polling requests must be counted in `requests` without evicting recent commands.
        let total_commands = MAX_RECENT_COMMANDS + 2;
        for i in 0..total_commands {
            let mut cmd_fut = pin!(target_proxy.send_command(AvcPanelCommand::Pause, true));
            let mut poll_status_fut = pin!(target_proxy.get_play_status());
            let mut poll_events_fut = pin!(target_proxy.get_events_supported());
            assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
            assert_matches!(
                exec.run_until_stalled(&mut cmd_fut),
                Poll::Ready(Ok(Ok(()))),
                "command {i} should succeed"
            );
            assert_matches!(exec.run_until_stalled(&mut poll_status_fut), Poll::Ready(Ok(Ok(_))));
            assert_matches!(exec.run_until_stalled(&mut poll_events_fut), Poll::Ready(Ok(Ok(_))));
        }

        // Oldest commands (0 and 1) should be evicted, leaving indices 2..12.
        let count = total_commands as u64;
        assert_data_tree!(@executor exec, inspector, root: {
            avrcp_handler: {
                registered: false,
                requests_received: count * 3,
                rejected_requests: 0u64,
                fidl_errors: 0u64,
                requests: {
                    send_command: count,
                    get_play_status: count,
                    get_events_supported: count,
                },
                recent_commands: {
                    "2": contains { request: "send_command", command: "Pause", pressed: true, outcome: "ok" },
                    "3": contains { request: "send_command" },
                    "4": contains { request: "send_command" },
                    "5": contains { request: "send_command" },
                    "6": contains { request: "send_command" },
                    "7": contains { request: "send_command" },
                    "8": contains { request: "send_command" },
                    "9": contains { request: "send_command" },
                    "10": contains { request: "send_command" },
                    "11": contains { request: "send_command" },
                },
            }
        });
    }

    #[fuchsia::test]
    fn track_pos_changed_drives_single_timer_in_loop() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let mut now = fasync::MonotonicInstant::from_nanos(555_555_555);
        exec.set_fake_time(now);

        let media_sessions = Arc::new(MediaSessions::create());
        let mut inspect = AvrcpHandlerInspect::default();
        let (discovery, _discovery_stream) = create_proxy_and_stream::<DiscoveryMarker>();
        let (watcher_proxy, watcher_stream) = create_proxy_and_stream::<SessionsWatcherMarker>();
        let mut watch_media_fut =
            pin!(media_sessions.watch_media_sessions(discovery, watcher_stream));
        let (target_proxy, target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        let mut handler_fut =
            pin!(handle_target_requests(target_stream, media_sessions.clone(), &mut inspect));
        assert_matches!(exec.run_until_stalled(&mut watch_media_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_eq!(None, fasync::TestExecutor::next_timer());

        fn send_session_update<F: std::future::Future<Output = Result<(), anyhow::Error>>>(
            exec: &mut fasync::TestExecutor,
            watcher_proxy: &fidl_fuchsia_media_sessions2::SessionsWatcherProxy,
            watch_media_fut: &mut std::pin::Pin<&mut F>,
            delta: &SessionInfoDelta,
        ) {
            let mut update_fut = pin!(watcher_proxy.session_updated(1, delta));
            assert_matches!(exec.run_until_stalled(watch_media_fut), Poll::Pending);
            assert_matches!(exec.run_until_stalled(&mut update_fut), Poll::Ready(Ok(())));
        }
        let playing_delta =
            SessionInfoDelta { player_status: Some(create_player_status()), ..Default::default() };
        send_session_update(&mut exec, &watcher_proxy, &mut watch_media_fut, &playing_delta);

        // Repeated large-interval registrations reuse one timer without retaining earlier
        // deadlines.
        let max_interval = zx::MonotonicDuration::from_seconds(i64::from(u32::MAX));
        for _ in 0..5 {
            let mut result_fut = target_proxy.watch_notification(
                NotificationEvent::TrackPosChanged,
                &Notification::default(),
                u32::MAX,
            );
            assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
            assert_eq!(fasync::TestExecutor::next_timer(), Some(now + max_interval));

            now += zx::MonotonicDuration::from_millis(1);
            exec.set_fake_time(now);
            media_sessions.update_notification_responders();
            assert_matches!(exec.run_until_stalled(&mut result_fut), Poll::Ready(Ok(Ok(_))));
        }

        // An unrelated request disarms the single timer once no deadlines remain.
        let mut events_fut = target_proxy.get_events_supported();
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut events_fut), Poll::Ready(Ok(Ok(_))));
        assert_eq!(None, fasync::TestExecutor::next_timer());

        // A shorter deadline supersedes a longer one, and evicting it restores the longer one.
        let mut long_fut = target_proxy.watch_notification(
            NotificationEvent::TrackPosChanged,
            &Notification::default(),
            u32::MAX,
        );
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_eq!(fasync::TestExecutor::next_timer(), Some(now + max_interval));
        let mut short_fut = target_proxy.watch_notification(
            NotificationEvent::TrackPosChanged,
            &Notification::default(),
            10,
        );
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_eq!(
            fasync::TestExecutor::next_timer(),
            Some(now + zx::MonotonicDuration::from_seconds(10))
        );
        let mut queued_futs: Vec<_> = (0..MAX_NOTIFICATION_EVENT_QUEUE_SIZE)
            .map(|_| {
                let fut = target_proxy.watch_notification(
                    NotificationEvent::TrackPosChanged,
                    &Notification::default(),
                    u32::MAX,
                );
                assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
                fut
            })
            .collect();
        assert_matches!(exec.run_until_stalled(&mut long_fut), Poll::Ready(Ok(Ok(_))));
        assert_matches!(exec.run_until_stalled(&mut short_fut), Poll::Ready(Ok(Ok(_))));
        assert_eq!(fasync::TestExecutor::next_timer(), Some(now + max_interval));

        // Removing the session clears queued responders; the next request disarms the timer.
        let mut remove_fut = pin!(watcher_proxy.session_removed(1));
        assert_matches!(exec.run_until_stalled(&mut watch_media_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut remove_fut), Poll::Ready(Ok(())));
        for fut in &mut queued_futs {
            assert_matches!(
                exec.run_until_stalled(fut),
                Poll::Ready(Ok(Err(TargetAvcError::RejectedAddressedPlayerChanged)))
            );
        }
        let mut events_fut = target_proxy.get_events_supported();
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut events_fut), Poll::Ready(Ok(Ok(_))));
        assert_eq!(None, fasync::TestExecutor::next_timer());

        // Early timer wakeup before `now` reaches the deadline re-arms it; expiry resolves it.
        send_session_update(&mut exec, &watcher_proxy, &mut watch_media_fut, &playing_delta);
        let deadline = now + zx::MonotonicDuration::from_seconds(10);
        let mut expire_fut = target_proxy.watch_notification(
            NotificationEvent::TrackPosChanged,
            &Notification::default(),
            10,
        );
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_eq!(exec.wake_next_timer(), Some(deadline));
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut expire_fut), Poll::Pending);
        assert_eq!(fasync::TestExecutor::next_timer(), Some(deadline));

        now = deadline;
        exec.set_fake_time(now);
        assert!(exec.wake_expired_timers());
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_matches!(
            exec.run_until_stalled(&mut expire_fut),
            Poll::Ready(Ok(Ok(Notification { pos: Some(10_060), .. })))
        );
        assert_eq!(None, fasync::TestExecutor::next_timer());

        // Stale timer firing after external removal is a no-op and clears the timer.
        let stale_deadline = now + zx::MonotonicDuration::from_seconds(10);
        let mut stale_fut = target_proxy.watch_notification(
            NotificationEvent::TrackPosChanged,
            &Notification::default(),
            10,
        );
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        let mut remove_fut = pin!(watcher_proxy.session_removed(1));
        assert_matches!(exec.run_until_stalled(&mut watch_media_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut remove_fut), Poll::Ready(Ok(())));
        assert_matches!(
            exec.run_until_stalled(&mut stale_fut),
            Poll::Ready(Ok(Err(TargetAvcError::RejectedAddressedPlayerChanged)))
        );
        now = stale_deadline;
        exec.set_fake_time(now);
        assert!(exec.wake_expired_timers());
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_eq!(None, fasync::TestExecutor::next_timer());

        // Zero-deadline registration resolves immediately without disturbing a parked timer, and
        // dropping the client stream exits immediately and unregisters the timer.
        let fast_delta = SessionInfoDelta {
            player_status: Some(PlayerStatus {
                player_state: Some(PlayerState::Playing),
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
        send_session_update(&mut exec, &watcher_proxy, &mut watch_media_fut, &fast_delta);
        let mut later_fut = target_proxy.watch_notification(
            NotificationEvent::TrackPosChanged,
            &Notification::default(),
            u32::MAX,
        );
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        let later_deadline = fasync::TestExecutor::next_timer().expect("timer armed");
        assert!(later_deadline > now);
        let mut immediate_fut = target_proxy.watch_notification(
            NotificationEvent::TrackPosChanged,
            &Notification::default(),
            1,
        );
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut immediate_fut), Poll::Ready(Ok(Ok(_))));
        assert_matches!(exec.run_until_stalled(&mut later_fut), Poll::Pending);
        assert_eq!(fasync::TestExecutor::next_timer(), Some(later_deadline));

        // Drop `later_fut` alongside `target_proxy` because a pending `QueryResponseFut` retains
        // the underlying client channel handle.
        drop(later_fut);
        drop(target_proxy);
        assert_matches!(exec.run_until_stalled(&mut handler_fut), Poll::Ready(Err(_)));
        assert_eq!(None, fasync::TestExecutor::next_timer());
    }
}
