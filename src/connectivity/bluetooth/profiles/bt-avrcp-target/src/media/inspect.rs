// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_bluetooth_avrcp as fidl_avrcp;
use fuchsia_async as fasync;
use fuchsia_inspect::{self as inspect, NumericProperty, Property};
use fuchsia_inspect_contrib::nodes::{MonotonicTimeProperty, NodeTimeExt};
use fuchsia_inspect_derive::{AttachError, IValue, Inspect};
use std::collections::HashMap;

use crate::media::media_sessions::MediaSessionId;
use crate::media::media_state::{MEDIA_SESSION_ADDRESSED_PLAYER_ID, SessionInfo};
use crate::types::NotificationData;
use crate::types::bounded_queue::BoundedQueue;

/// Inspect representation of a single tracked `MediaSession`.
///
/// Owned by [`MediaSessionsInspect`] (not cloned with [`crate::media::media_state::MediaState`])
/// so its node is removed from Inspect immediately when `SessionRemoved` drops the session.
#[derive(Debug)]
struct MediaStateInspect {
    /// Kept alive for the lifetime of this session node so child nodes and properties persist.
    _inspect_node: inspect::Node,
    play_status_node: inspect::Node,
    repeat_status_mode: inspect::StringProperty,
    shuffle_mode: inspect::StringProperty,
    /// Kept alive for `repeat_status_mode` and `shuffle_mode`.
    _player_application_settings_node: inspect::Node,
    media_info_node: inspect::Node,
    battery_status: inspect::StringProperty,
    updates_received: inspect::UintProperty,
    last_updated: MonotonicTimeProperty,
}

impl MediaStateInspect {
    fn new(
        parent: &inspect::Node,
        id: MediaSessionId,
        info: &SessionInfo,
        now: zx::MonotonicInstant,
    ) -> Self {
        let node = parent.create_child(id.0.to_string());
        let play_status_node = node.create_child("play_status");
        let player_application_settings_node = node.create_child("player_application_settings");
        let settings = info.player_application_settings();
        let repeat_status_mode = player_application_settings_node.create_string(
            "repeat_status_mode",
            format!("{:?}", settings.get_repeat_status_mode()),
        );
        let shuffle_mode = player_application_settings_node
            .create_string("shuffle_mode", format!("{:?}", settings.get_shuffle_mode()));
        let media_info_node = node.create_child("media_info");
        let battery_status =
            node.create_string("battery_status", format!("{:?}", info.battery_status()));
        let updates_received = node.create_uint("updates_received", 1);
        let last_updated = node.create_time_at("last_updated", now);

        let inspect = Self {
            _inspect_node: node,
            play_status_node,
            repeat_status_mode,
            shuffle_mode,
            _player_application_settings_node: player_application_settings_node,
            media_info_node,
            battery_status,
            updates_received,
            last_updated,
        };
        inspect.record_play_status(info);
        inspect.record_media_info(info);
        inspect
    }

    fn record_update(&self, info: &SessionInfo, now: zx::MonotonicInstant) {
        self.record_play_status(info);
        let settings = info.player_application_settings();
        self.repeat_status_mode.set(&format!("{:?}", settings.get_repeat_status_mode()));
        self.shuffle_mode.set(&format!("{:?}", settings.get_shuffle_mode()));
        self.record_media_info(info);
        self.battery_status.set(&format!("{:?}", info.battery_status()));
        let _ = self.updates_received.add(1);
        self.last_updated.set_at(now);
    }

    fn record_battery_status(&self, status: fidl_avrcp::BatteryStatus) {
        self.battery_status.set(&format!("{status:?}"));
    }

    fn record_play_status(&self, info: &SessionInfo) {
        let play_status = info.get_play_status();
        let playback_rate = info.get_playback_rate();
        self.play_status_node.atomic_update(|node| {
            node.clear_recorded();
            node.record_string(
                "playback_status",
                format!("{:?}", play_status.get_playback_status()),
            );
            if let Some(song_length_ms) = play_status.song_length() {
                node.record_uint("song_length_ms", u64::from(song_length_ms));
            }
            if let Some(song_position_ms) = play_status.song_position {
                node.record_uint("song_position_ms", u64::from(song_position_ms));
            }
            if let Some(rate) = playback_rate {
                let timeline_fn = rate.timeline_function();
                node.record_child("timeline_function", |child| {
                    child.record_int("subject_time", timeline_fn.subject_time);
                    child.record_int("reference_time", timeline_fn.reference_time);
                    child.record_uint("subject_delta", u64::from(timeline_fn.subject_delta));
                    child.record_uint("reference_delta", u64::from(timeline_fn.reference_delta));
                });
            }
        });
    }

    fn record_media_info(&self, info: &SessionInfo) {
        let media_info = info.get_media_info();
        // Avoid recording raw media metadata strings (title, artist, album, track number, genre)
        // in Inspect so user listening history is not exposed in feedback reports.
        self.media_info_node.atomic_update(|node| {
            node.clear_recorded();
            node.record_uint("track_id", info.track_id());
            node.record_bool("has_title", media_info.has_title());
            node.record_bool("has_artist_name", media_info.has_artist_name());
            node.record_bool("has_album_name", media_info.has_album_name());
            node.record_bool("has_track_number", media_info.has_track_number());
            node.record_bool("has_genre", media_info.has_genre());
        });
    }
}

/// Inspect tree backing [`crate::media::media_sessions::MediaSessions`].
#[derive(Debug, Default)]
pub(crate) struct MediaSessionsInspect {
    inspect_node: inspect::Node,
    watcher_active: inspect::BoolProperty,
    active_session_id: IValue<Option<u64>>,
    sessions_node: inspect::Node,
    sessions: HashMap<MediaSessionId, MediaStateInspect>,
    outstanding_notifications_node: inspect::Node,
}

impl Inspect for &mut MediaSessionsInspect {
    fn iattach(self, parent: &inspect::Node, name: impl AsRef<str>) -> Result<(), AttachError> {
        self.inspect_node = parent.create_child(name.as_ref());
        self.inspect_node
            .record_uint("addressed_player_id", u64::from(MEDIA_SESSION_ADDRESSED_PLAYER_ID));
        self.watcher_active = self.inspect_node.create_bool("watcher_active", false);
        self.active_session_id.iattach(&self.inspect_node, "active_session_id")?;
        self.sessions_node = self.inspect_node.create_child("sessions");
        self.sessions.clear();
        self.outstanding_notifications_node =
            self.inspect_node.create_child("outstanding_notifications");
        Ok(())
    }
}

impl MediaSessionsInspect {
    pub fn set_watcher_active(&self, active: bool) {
        self.watcher_active.set(active);
    }

    pub fn record_active_session_id(&mut self, id: Option<MediaSessionId>) {
        self.active_session_id.iset(id.map(|id| id.0));
    }

    pub fn record_session_update(&mut self, id: MediaSessionId, info: &SessionInfo) {
        let now = fasync::MonotonicInstant::now().into();
        if let Some(session) = self.sessions.get(&id) {
            session.record_update(info, now);
        } else {
            let entry = MediaStateInspect::new(&self.sessions_node, id, info, now);
            let _ = self.sessions.insert(id, entry);
        }
    }

    pub fn remove_session(&mut self, id: &MediaSessionId) {
        let _ = self.sessions.remove(id);
    }

    pub fn record_battery_status(&self, id: &MediaSessionId, status: fidl_avrcp::BatteryStatus) {
        if let Some(session) = self.sessions.get(id) {
            session.record_battery_status(status);
        }
    }

    pub fn update_outstanding_notifications(
        &self,
        notifications: &HashMap<fidl_avrcp::NotificationEvent, BoundedQueue<NotificationData>>,
    ) {
        self.outstanding_notifications_node.atomic_update(|node| {
            node.clear_recorded();
            for (event_id, queue) in notifications {
                if !queue.is_empty() {
                    node.record_uint(format!("{event_id:?}"), queue.len() as u64);
                }
            }
        });
    }
}
