// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::format_err;
use bt_avctp::{AvcCommandType, Error as AvctpError};
use fidl_fuchsia_bluetooth_avrcp as fidl_avrcp;
use fuchsia_sync::Mutex;
use futures::channel::mpsc;
use futures::stream::{FusedStream, Stream};
use futures::{Future, StreamExt};
use log::debug;
use packet_encoding::{Decodable, Encodable};
use std::collections::{HashSet, VecDeque};
use std::mem::discriminant;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker};

use crate::packets::{Error as PacketError, *};
use crate::peer::{AVCTPConnectionType, BackoffBehavior, BrowsablePlayer, RemotePeerHandle};
use crate::types::PeerError as Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControllerEvent {
    PlaybackStatusChanged(PlaybackStatus),
    TrackIdChanged(u64),
    PlaybackPosChanged(u32),
    VolumeChanged(u8),
    AvailablePlayersChanged,
    AddressedPlayerChanged(u16),
}

#[derive(Debug)]
struct ControllerEventQueue {
    /// Pending events, strictly bounded to at most one entry per [`ControllerEvent`] variant.
    pending: VecDeque<ControllerEvent>,
    waker: Option<Waker>,
    closed: bool,
}

impl ControllerEventQueue {
    fn new(initial_events: impl IntoIterator<Item = ControllerEvent>) -> Self {
        let mut queue = Self { pending: VecDeque::new(), waker: None, closed: false };
        for event in initial_events {
            let _ = queue.push(event);
        }
        queue
    }

    /// Inserts `event` at the back of the queue, removing any older queued event with the same
    /// variant so the queue stays bounded to at most one entry per variant while preserving
    /// causal order relative to other variants. Returns a stored waker to wake after dropping the
    /// mutex guard.
    fn push(&mut self, event: ControllerEvent) -> Option<Waker> {
        let event_discriminant = discriminant(&event);
        if let Some(pos) =
            self.pending.iter().position(|queued| discriminant(queued) == event_discriminant)
        {
            let _ = self.pending.remove(pos);
        }
        self.pending.push_back(event);
        self.waker.take()
    }
}

/// Bounded stream of [`ControllerEvent`] updates for a single listener.
///
/// Pending updates coalesce per variant, bounding memory to the number of [`ControllerEvent`]
/// variants regardless of consumer polling rate.
#[derive(Debug)]
pub struct ControllerEventStream {
    queue: Arc<Mutex<ControllerEventQueue>>,
    terminated: bool,
}

impl ControllerEventStream {
    /// Pops the next queued event without blocking, returning `None` if no event is immediately
    /// available.
    pub fn try_recv(&mut self) -> Option<ControllerEvent> {
        if self.terminated {
            return None;
        }
        self.queue.lock().pending.pop_front()
    }
}

impl Stream for ControllerEventStream {
    type Item = ControllerEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.terminated {
            return Poll::Ready(None);
        }
        let mut guard = self.queue.lock();
        if let Some(event) = guard.pending.pop_front() {
            return Poll::Ready(Some(event));
        }
        if guard.closed {
            drop(guard);
            self.terminated = true;
            return Poll::Ready(None);
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl FusedStream for ControllerEventStream {
    fn is_terminated(&self) -> bool {
        self.terminated
    }
}

/// Producer handle paired with a [`ControllerEventStream`].
///
/// Holds a weak reference to the queue so dropping the stream allows the next notification to
/// detect disconnection and prune the listener.
#[derive(Debug)]
pub(super) struct ControllerEventSender {
    queue: Weak<Mutex<ControllerEventQueue>>,
}

impl ControllerEventSender {
    /// Returns `true` if the paired [`ControllerEventStream`] has been dropped.
    pub(super) fn is_closed(&self) -> bool {
        self.queue.strong_count() == 0
    }

    /// Enqueues `event` into the paired stream (coalescing by variant) and wakes its consumer.
    /// Returns `false` if the stream has been dropped.
    pub(super) fn send(&self, event: ControllerEvent) -> bool {
        let Some(queue) = self.queue.upgrade() else {
            return false;
        };
        let waker = queue.lock().push(event);
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }
}

impl Drop for ControllerEventSender {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.upgrade() {
            let waker = {
                let mut guard = queue.lock();
                guard.closed = true;
                guard.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

pub(super) fn controller_event_channel(
    initial_events: impl IntoIterator<Item = ControllerEvent>,
) -> (ControllerEventSender, ControllerEventStream) {
    let queue = Arc::new(Mutex::new(ControllerEventQueue::new(initial_events)));
    let sender = ControllerEventSender { queue: Arc::downgrade(&queue) };
    let stream = ControllerEventStream { queue, terminated: false };
    (sender, stream)
}

impl From<Error> for fidl_avrcp::BrowseControllerError {
    fn from(e: Error) -> Self {
        match e {
            Error::PacketError(_) => fidl_avrcp::BrowseControllerError::PacketEncoding,
            Error::AvctpError(AvctpError::Timeout) => fidl_avrcp::BrowseControllerError::TimedOut,
            Error::AvctpError(
                AvctpError::PeerDisconnected | AvctpError::PeerWrite(zx::Status::PEER_CLOSED),
            ) => fidl_avrcp::BrowseControllerError::RemoteNotConnected,
            Error::AvctpError(_) => fidl_avrcp::BrowseControllerError::ProtocolError,
            Error::RemoteNotFound => fidl_avrcp::BrowseControllerError::RemoteNotConnected,
            Error::CommandNotSupported => fidl_avrcp::BrowseControllerError::CommandNotImplemented,
            Error::CommandFailed => fidl_avrcp::BrowseControllerError::CommandRejected,
            Error::ConnectionFailure(_) => fidl_avrcp::BrowseControllerError::ConnectionError,
            Error::UnexpectedResponse => fidl_avrcp::BrowseControllerError::CommandUnexpected,
            _ => fidl_avrcp::BrowseControllerError::UnknownFailure,
        }
    }
}

fn into_media_element_item(
    x: fidl_avrcp::FileSystemItem,
) -> Result<fidl_avrcp::MediaElementItem, fidl_avrcp::BrowseControllerError> {
    match x {
        fidl_avrcp::FileSystemItem::MediaElement(m) => Ok(m),
        _ => Err(fidl_avrcp::BrowseControllerError::PacketEncoding),
    }
}

/// RAII handle representing a controller client's `TRACK_POS` notification interval subscription.
/// Dropping the handle automatically unregisters the client from the remote peer.
#[derive(Debug)]
pub struct PositionChangeSubscription {
    peer: RemotePeerHandle,
    id: u64,
}

impl PositionChangeSubscription {
    /// Updates the client's requested playback position change interval in seconds.
    pub fn set_interval(&mut self, interval_secs: u32) {
        self.peer.update_position_change_subscription(self.id, interval_secs);
    }
}

impl Drop for PositionChangeSubscription {
    fn drop(&mut self) {
        self.peer.remove_position_change_subscription(self.id);
    }
}

/// Controller interface for a remote peer returned by the PeerManager using the
/// ControllerRequest stream for a given ControllerRequest.
#[derive(Debug)]
pub struct Controller {
    peer: RemotePeerHandle,
}

impl Controller {
    pub(crate) fn new(peer: RemotePeerHandle) -> Controller {
        Controller { peer }
    }

    // Waits for the underlying peer control connection to be established for this controller.
    pub async fn wait_for_control_connection(&self) -> Result<(), Error> {
        if self.peer.is_control_connected() {
            return Ok(());
        }
        let (sender, mut receiver) = mpsc::unbounded();
        self.peer.add_connection_listener(sender);
        self.peer.request_control_connection();

        while let Some(connection) = receiver.next().await {
            match connection {
                (AVCTPConnectionType::Control, true) => return Ok(()),
                _ => {}
            }
        }
        Err(Error::ConnectionFailure(format_err!(
            "connection listener closed before control connection was completed"
        )))
    }

    // Waits for the underlying peer browse connection to be established for this controller.
    pub async fn wait_for_browse_connection(&self) -> Result<(), Error> {
        if self.peer.target_supports_browsing() == Some(false) {
            return Err(Error::CommandNotSupported);
        }
        if self.peer.is_browse_connected() {
            return Ok(());
        }

        let (sender, mut receiver) = mpsc::unbounded();
        self.peer.add_connection_listener(sender);
        self.peer.request_browse_connection();

        while let Some(connection) = receiver.next().await {
            match connection {
                (AVCTPConnectionType::Browse, _)
                    if self.peer.target_supports_browsing() == Some(false) =>
                {
                    return Err(Error::CommandNotSupported);
                }
                (AVCTPConnectionType::Browse, true) => return Ok(()),
                _ => {}
            }
        }
        Err(Error::ConnectionFailure(format_err!(
            "connection listener closed before browse connection was completed"
        )))
    }

    /// Sends a AVC key press and key release passthrough command.
    pub async fn send_keypress(&self, avc_keycode: u8) -> Result<(), Error> {
        {
            // key_press
            let payload_1 = &[avc_keycode, 0x00];
            let _ = self.peer.send_avc_passthrough(payload_1).await?;
        }
        {
            // key_release
            let payload_2 = &[avc_keycode | 0x80, 0x00];
            self.peer.send_avc_passthrough(payload_2).await
        }
    }

    /// Sends SetAbsoluteVolume command to the peer.
    /// Returns the volume as reported by the peer.
    pub async fn set_absolute_volume(&self, volume: u8) -> Result<u8, Error> {
        let cmd = SetAbsoluteVolumeCommand::new(volume)?;
        debug!("set_absolute_volume send command {:?}", cmd);
        let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
        let response = SetAbsoluteVolumeResponse::decode(&buf[..])?;
        debug!("set_absolute_volume received response {:?}", response);
        Ok(response.volume())
    }

    /// Sends GetElementAttributes command to the peer.
    /// Returns all the media attributes received as a response or an error.
    pub async fn get_media_attributes(&self) -> Result<fidl_avrcp::MediaAttributes, Error> {
        let cmd = GetElementAttributesCommand::all_attributes();
        debug!("get_media_attributes send command {:?}", cmd);
        let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
        let response = GetElementAttributesResponse::decode(&buf[..])?;
        debug!("get_media_attributes received response {:?}", response);
        Ok(response.0.into())
    }

    /// Send a GetCapabilities command requesting all supported events by the peer.
    /// Returns the supported NotificationEventIds by the peer or an error.
    pub async fn get_supported_events(&self) -> Result<HashSet<NotificationEventId>, Error> {
        self.peer.get_supported_events().await
    }

    /// Send a GetPlayStatus command requesting current status of playing media.
    /// Returns the PlayStatus of current media on the peer, or an error.
    pub async fn get_play_status(&self) -> Result<fidl_avrcp::PlayStatus, Error> {
        let cmd = GetPlayStatusCommand::new();
        debug!("get_play_status send command {:?}", cmd);
        let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
        let response = GetPlayStatusResponse::decode(&buf[..])?;
        debug!("get_play_status received response {:?}", response);
        let mut play_status = fidl_avrcp::PlayStatus::default();
        play_status.song_length = if response.song_length != SONG_LENGTH_NOT_SUPPORTED {
            Some(response.song_length)
        } else {
            None
        };
        play_status.song_position = if response.song_position != SONG_POSITION_NOT_SUPPORTED {
            Some(response.song_position)
        } else {
            None
        };
        play_status.playback_status = Some(response.playback_status.into());
        Ok(play_status)
    }

    pub async fn get_current_player_application_settings(
        &self,
        attribute_ids: Vec<PlayerApplicationSettingAttributeId>,
    ) -> Result<PlayerApplicationSettings, Error> {
        let cmd = GetCurrentPlayerApplicationSettingValueCommand::new(attribute_ids);
        debug!("get_current_player_application_settings command {:?}", cmd);
        let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
        let response = GetCurrentPlayerApplicationSettingValueResponse::decode(&buf[..])?;
        Ok(response.try_into()?)
    }

    pub async fn get_all_player_application_settings(
        &self,
    ) -> Result<PlayerApplicationSettings, Error> {
        // Get all the supported attributes.
        let cmd = ListPlayerApplicationSettingAttributesCommand::new();
        debug!("list_player_application_setting_attributes command {:?}", cmd);
        let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
        let response = ListPlayerApplicationSettingAttributesResponse::decode(&buf[..])?;
        let attribute_ids = response.player_application_setting_attribute_ids();
        if attribute_ids.is_empty() {
            return Ok(PlayerApplicationSettings::new(None, None, None, None));
        }

        // Get the text information of supported attributes.
        // TODO(https://fxbug.dev/42117316): Get attribute text information for only custom attributes.
        let cmd = GetPlayerApplicationSettingAttributeTextCommand::new(attribute_ids.clone());
        debug!("get_player_application_setting_attribute_text command {:?}", cmd);
        let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
        let _text_response = GetPlayerApplicationSettingAttributeTextResponse::decode(&buf[..])?;

        // For each attribute returned, get the set of possible values and text.
        for &attribute in &attribute_ids {
            let cmd = ListPlayerApplicationSettingValuesCommand::new(attribute);
            debug!("list_player_application_setting_values command {:?}", cmd);
            let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
            let list_response = ListPlayerApplicationSettingValuesResponse::decode(&buf[..])?;

            // TODO(https://fxbug.dev/42117316): Get value text information for only custom attributes.
            let cmd = GetPlayerApplicationSettingValueTextCommand::new(
                attribute,
                list_response.player_application_setting_value_ids(),
            );
            debug!("get_player_application_setting_value_text command {:?}", cmd);
            let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
            let value_text_response =
                GetPlayerApplicationSettingValueTextResponse::decode(&buf[..])?;
            debug!(
                "Response from get_player_application_setting_value_text: {:?}",
                value_text_response
            );
        }

        // TODO(https://fxbug.dev/42117316): Use return value of ListPlayerApplicationSettingValuesResponse::decode()
        // to get current custom settings. For now, get current settings for default settings.
        self.get_current_player_application_settings(attribute_ids).await
    }

    pub async fn get_player_application_settings(
        &self,
        attribute_ids: Vec<PlayerApplicationSettingAttributeId>,
    ) -> Result<PlayerApplicationSettings, Error> {
        if attribute_ids.is_empty() {
            self.get_all_player_application_settings().await
        } else {
            self.get_current_player_application_settings(attribute_ids).await
        }
    }

    pub async fn set_player_application_settings(
        &self,
        requested_settings: PlayerApplicationSettings,
    ) -> Result<PlayerApplicationSettings, Error> {
        let settings_vec = settings_to_vec(&requested_settings);

        // Default the returned `set_settings` to be the input `requested_settings`.
        let mut set_settings = requested_settings.clone();

        // If the command fails, the target did not accept the setting. Reflect
        // this in the returned `set_settings`.
        for setting in settings_vec {
            let cmd = SetPlayerApplicationSettingValueCommand::new(vec![setting]);
            debug!("set_player_application_settings command {:?}", cmd);
            let response_buf = self.peer.send_vendor_dependent_command(&cmd).await;

            match response_buf {
                Ok(buf) => {
                    let _ = SetPlayerApplicationSettingValueResponse::decode(&buf[..])?;
                }
                Err(_) => {
                    set_settings.clear_attribute(setting.0);
                }
            }
        }
        Ok(set_settings)
    }

    pub async fn inform_battery_status(
        &self,
        battery_status: fidl_avrcp::BatteryStatus,
    ) -> Result<(), Error> {
        let cmd = InformBatteryStatusOfCtCommand::new(battery_status);
        debug!("inform_battery_status_of_ct command {:?}", cmd);
        let buf = self.peer.send_vendor_dependent_command(&cmd).await?;
        let response = InformBatteryStatusOfCtResponse::decode(&buf[..])?;
        debug!("inform_battery_status_of_ct received response {:?}", response);
        Ok(())
    }

    /// Sends a raw vendor dependent AVC command on the control channel. Returns the response
    /// from the peer or an error. Used by the test controller and intended only for debugging.
    pub async fn send_raw_vendor_command<'a>(
        &'a self,
        command_type: AvcCommandType,
        pdu_id: u8,
        payload: &'a [u8],
    ) -> Result<Vec<u8>, Error> {
        let command =
            RawVendorDependentPacket::new(command_type, PduId::try_from(pdu_id)?, payload);
        self.peer.send_vendor_dependent_command(&command).await
    }

    /// Sends a command over the browse channel to set the browsed player. If the peer
    /// responded with a success code, sets the browsed player to the player ID otherwise
    /// clears the previously set browsed player. Returns the response from from the peer
    /// or an error. Used by the test controller and intended only for debugging.
    pub async fn set_browsed_player(
        &self,
        player_id: u16,
    ) -> Result<(), fidl_avrcp::BrowseControllerError> {
        let cmd = SetBrowsedPlayerCommand::new(player_id);
        let err: fidl_avrcp::BrowseControllerError =
            match self.send_browse_command(PduId::SetBrowsedPlayer, cmd).await {
                Ok(buf) => match SetBrowsedPlayerResponse::decode(&buf[..]) {
                    Ok(SetBrowsedPlayerResponse::Success(r)) => {
                        self.peer.set_browsable_player(Some(BrowsablePlayer::new(player_id, r)));
                        return Ok(());
                    }
                    Ok(SetBrowsedPlayerResponse::Failure(status)) => status.into(),
                    Err(e) => e.into(),
                },
                Err(e) => e.into(),
            };
        // Clear the previously-set browsed player if we failed to
        // set the new browsed player.
        self.peer.set_browsable_player(None);
        Err(err)
    }

    /// Returns the currently set browsed player without initiating a browse connection.
    ///
    /// Control-channel callers (such as `Controller::GetMediaAttributes`) use this to probe
    /// browsing state without triggering an outgoing browse connection.
    pub fn get_browsed_player(&self) -> Result<BrowsablePlayer, fidl_avrcp::BrowseControllerError> {
        // AVRCP 1.6.2 Section 6.9.3 states that `SetBrowsedPlayer` command
        // shall be sent successfully before any other commands are sent on the
        // browsing channel except GetFolderItems in the Media Player List
        // scope.
        let lock = self.peer.peer.read();
        if !lock.browse_connected() {
            return Err(fidl_avrcp::BrowseControllerError::RemoteNotConnected);
        }
        lock.browsable_player.clone().ok_or(fidl_avrcp::BrowseControllerError::NoAvailablePlayers)
    }

    /// Returns the currently set browsed player, or schedules a browse connection attempt
    /// (respecting any active control reconnect back-off) and returns `RemoteNotConnected` if
    /// the browse channel is disconnected.
    fn get_browsed_player_or_connect(
        &self,
    ) -> Result<BrowsablePlayer, fidl_avrcp::BrowseControllerError> {
        self.get_browsed_player().inspect_err(|e| {
            if *e == fidl_avrcp::BrowseControllerError::RemoteNotConnected {
                self.peer.schedule_browse_connection(BackoffBehavior::Wait);
            }
        })
    }

    /// Clears the cached browsed player without sending a browse channel command.
    pub fn clear_browsed_player(&self) {
        self.peer.set_browsable_player(None);
    }

    pub async fn get_folder_items(
        &self,
        cmd: GetFolderItemsCommand,
    ) -> Result<GetFolderItemsResponseParams, fidl_avrcp::BrowseControllerError> {
        let buf = self.send_browse_command(PduId::GetFolderItems, cmd).await?;
        let response = GetFolderItemsResponse::decode(&buf[..])?;
        debug!("get_folder_items received response {:?}", response);
        match response {
            GetFolderItemsResponse::Failure(status) => Err(status.into()),
            GetFolderItemsResponse::Success(r) => Ok(r),
        }
    }

    pub async fn get_file_system_items(
        &self,
        start_index: u32,
        end_index: u32,
        attribute_option: fidl_avrcp::AttributeRequestOption,
    ) -> Result<Vec<fidl_avrcp::FileSystemItem>, fidl_avrcp::BrowseControllerError> {
        let _ = self.get_browsed_player_or_connect()?;

        let cmd = GetFolderItemsCommand::new_virtual_file_system(
            start_index,
            end_index,
            attribute_option,
        );
        let response = self.get_folder_items(cmd).await?;
        response.item_list().into_iter().map(TryInto::try_into).collect()
    }

    /// Returns the list of media players from `start_index` up to `end_index`.
    /// If `update_players_info` is set to true, updates the peer with players information.
    pub async fn get_media_player_items(
        &mut self,
        start_index: u32,
        end_index: u32,
        update_players_info: bool,
    ) -> Result<Vec<fidl_avrcp::MediaPlayerItem>, fidl_avrcp::BrowseControllerError> {
        // AVRCP 1.6.2 Section 6.9.3 states that GetFolderItems in the Media Player List scope command can be sent before
        // SetBrowsedPlayer command is sent over the browse channel.
        let cmd = GetFolderItemsCommand::new_media_player_list(start_index, end_index);
        let response = self.get_folder_items(cmd).await?;
        let players = response
            .item_list()
            .into_iter()
            .map(|i| i.try_into_media_player())
            .collect::<Result<Vec<MediaPlayerItem>, PacketError>>()
            .map_err(|e| fidl_avrcp::BrowseControllerError::from(e))?;
        if update_players_info {
            self.peer.peer.write().update_available_players(&players);
        }
        Ok(players.into_iter().map(Into::into).collect())
    }

    pub async fn get_now_playing_items(
        &self,
        start_index: u32,
        end_index: u32,
        attribute_option: fidl_avrcp::AttributeRequestOption,
    ) -> Result<Vec<fidl_avrcp::MediaElementItem>, fidl_avrcp::BrowseControllerError> {
        let _ = self.get_browsed_player_or_connect()?;

        let cmd =
            GetFolderItemsCommand::new_now_playing_list(start_index, end_index, attribute_option);
        let response = self.get_folder_items(cmd).await?;
        response
            .item_list()
            .into_iter()
            .map(|item| item.try_into().and_then(into_media_element_item))
            .collect()
    }

    /// Changes directory from the current directory.
    /// If folder_uid is set to some value, it will invoke a ChangePath
    /// command with direction set to Folder Down.
    /// Otherwise, it will invoke a ChangePath command with direction set to
    /// Folder Up.
    /// If the command was successful, returns the number of items in the
    /// changed directory. Otherwise, error is returned.
    pub async fn change_directory(
        &self,
        folder_uid: Option<u64>,
    ) -> Result<u32, fidl_avrcp::BrowseControllerError> {
        let player = self.get_browsed_player_or_connect()?;

        let cmd = ChangePathCommand::new(player.uid_counter(), folder_uid)
            .map_err(|_| fidl_avrcp::BrowseControllerError::PacketEncoding)?;
        let buf = self.send_browse_command(PduId::ChangePath, cmd).await?;
        let response = ChangePathResponse::decode(&buf[..])?;
        debug!("change_directory received response {:?}", response);
        match response {
            ChangePathResponse::Failure(status) => Err(status.into()),
            ChangePathResponse::Success { num_of_items } => Ok(num_of_items),
        }
    }

    pub async fn play_item(
        &self,
        uid: u64,
        scope: Scope,
    ) -> Result<(), fidl_avrcp::BrowseControllerError> {
        let player = self.get_browsed_player_or_connect()?;

        let cmd = PlayItemCommand::new(scope, uid, player.uid_counter())?;
        let buf = self
            .peer
            .send_vendor_dependent_command(&cmd)
            .await
            .map_err(Into::<fidl_avrcp::BrowseControllerError>::into)?;
        let response = PlayItemResponse::decode(&buf[..]).map_err(|e| Error::PacketError(e))?;
        debug!("play_item received response {:?}", response);

        match response.status() {
            StatusCode::Success => Ok(()),
            e => Err(e.into()),
        }
    }

    /// Get item attributes from the now playing list using the browse channel.
    pub async fn get_item_attributes(
        &self,
        uid: u64,
    ) -> Result<fidl_avrcp::MediaAttributes, fidl_avrcp::BrowseControllerError> {
        let player = self.get_browsed_player()?;

        let cmd =
            GetItemAttributesCommand::from_now_playing_list(uid, player.uid_counter(), vec![]);
        let buf = self.send_browse_command(PduId::GetItemAttributes, cmd).await?;
        let response = GetItemAttributesResponse::decode(&buf[..])?;
        debug!("get_item_attributes received response {:?}", response);
        match response {
            GetItemAttributesResponse::Failure(status) => Err(status.into()),
            GetItemAttributesResponse::Success(attributes) => Ok(attributes.into()),
        }
    }

    async fn send_browse_command(
        &self,
        pdu_id: PduId,
        command: impl Encodable<Error = PacketError>,
    ) -> Result<Vec<u8>, Error> {
        let mut payload = vec![0; command.encoded_len()];
        let _ = command.encode(&mut payload[..])?;
        self.send_raw_browse_command(u8::from(&pdu_id), &payload).await
    }

    pub fn send_raw_browse_command<'a>(
        &'a self,
        pdu_id: u8,
        payload: &'a [u8],
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + 'a {
        self.peer.send_browse_command(pdu_id, payload)
    }

    /// For the FIDL test controller. Informational only and intended for logging only. The state is
    /// inherently racey.
    pub fn is_control_connected(&self) -> bool {
        self.peer.is_control_connected()
    }

    /// For the FIDL test browse controller. Informational only and intended for logging only. The state is
    /// inherently racey.
    pub fn is_browse_connected(&self) -> bool {
        self.peer.is_browse_connected()
    }

    /// Creates a new bounded coalescing stream for receiving notification events from the peer,
    /// seeded with the currently cached notification state.
    pub fn add_event_listener(&self) -> ControllerEventStream {
        self.peer.add_control_listener()
    }

    /// Subscribes to playback position change notifications with the requested interval in seconds.
    /// The subscription remains active until the returned [`PositionChangeSubscription`] is dropped.
    pub fn subscribe_position_change(&self, interval_secs: u32) -> PositionChangeSubscription {
        let id = self.peer.subscribe_position_change(interval_secs);
        PositionChangeSubscription { peer: self.peer.clone(), id }
    }

    /// Returns the most recently cached playback position for this peer, if any.
    pub fn cached_playback_position(&self) -> Option<u32> {
        self.peer.cached_playback_position()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    use crate::peer::MAX_CONNECTION_EST_TIME;
    use crate::peer::tests::*;
    use crate::peer_manager::TargetDelegate;
    use fuchsia_async::DurationExt;
    use fuchsia_bluetooth::profile::avrcp::{
        AvrcpProtocolVersion, AvrcpService, AvrcpTargetFeatures,
    };
    use test_profile_server::{ConnectChannel, TestProfileServer};

    use assert_matches::assert_matches;
    use async_utils::PollExt;
    use bt_avctp::{AvcPacketType, AvcPeer, AvcResponseType, AvctpCommandStream, AvctpPeer};
    use bt_channel_test_support::{Transport, create_test_channels};
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_bluetooth::ErrorCode;
    use fidl_fuchsia_bluetooth_avrcp::AttributeRequestOption;
    use fidl_fuchsia_bluetooth_bredr::ProfileMarker;
    use fuchsia_async as fasync;
    use fuchsia_bluetooth::profile::Psm;
    use fuchsia_bluetooth::types::PeerId;
    use futures::TryStreamExt;
    use std::pin::pin;
    use std::sync::Arc;
    use test_case::test_case;

    const PLAYER_ID: u16 = 1004;
    const UID_COUNTER: u16 = 1;

    fn set_browsed_player(
        exec: &mut fasync::TestExecutor,
        controller: &Controller,
        avctp_cmd_stream: &mut AvctpCommandStream,
    ) {
        let set_browsed_player_fut = controller.set_browsed_player(PLAYER_ID);
        let mut set_browsed_player_fut = pin!(set_browsed_player_fut);

        exec.run_until_stalled(&mut set_browsed_player_fut).expect_pending("should not be ready");
        let command = get_next_avctp_command(exec, avctp_cmd_stream);
        // Ensure command params are correct.
        let params = decode_avctp_command(&command, PduId::SetBrowsedPlayer);
        let cmd =
            SetBrowsedPlayerCommand::decode(&params).expect("should have received valid command");
        assert_eq!(cmd.player_id(), PLAYER_ID);
        // Create mock response.
        let resp =
            SetBrowsedPlayerResponse::new_success(UID_COUNTER, 1, vec!["folder1".to_string()])
                .expect("should be initialized");
        send_avctp_response(PduId::SetBrowsedPlayer, &resp, &command);

        assert_matches!(
            exec.run_until_stalled(&mut set_browsed_player_fut).expect("should be ready"),
            Ok(())
        );
    }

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

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_media_player_items(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (mut controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        // Mock response returning 1 player item.
        let resp = GetFolderItemsResponse::new_success(
            1,
            vec![BrowseableItem::MediaPlayer(MediaPlayerItem::new(
                1,
                fidl_avrcp::MajorPlayerType::AUDIO.bits(),
                0,
                PlaybackStatus::Stopped,
                [0, 0],
                "player 1".to_string(),
            ))],
        );

        // Get media player items without updating the peer.
        {
            let get_media_players_fut = controller.get_media_player_items(0, 5, false);
            let mut get_media_players_fut = pin!(get_media_players_fut);

            exec.run_until_stalled(&mut get_media_players_fut).expect_pending("result not ready");
            let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
            // Ensure command params are correct.
            let params = decode_avctp_command(&command, PduId::GetFolderItems);
            let cmd =
                GetFolderItemsCommand::decode(&params).expect("should have received valid command");
            assert_matches!(cmd.scope(),
            Scope::MediaPlayerList => {
                assert_eq!(cmd.start_item(), 0);
                assert_eq!(cmd.end_item(), 5);
                assert!(cmd.attribute_list().is_none());
            });
            // Create mock response.

            send_avctp_response(PduId::GetFolderItems, &resp, &command);

            assert_matches!(
                exec.run_until_stalled(&mut get_media_players_fut).expect("should be ready"),
                Ok(list) if list.len() == 1);
        }
        // Peer's available player info is not updated.
        assert_eq!(controller.peer.peer.read().available_players.len(), 0);

        // Get media player items and update the peer afterwards.
        {
            let get_media_players_fut = controller.get_media_player_items(0, 5, true);
            let mut get_media_players_fut = pin!(get_media_players_fut);

            exec.run_until_stalled(&mut get_media_players_fut).expect_pending("result not ready");
            let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
            send_avctp_response(PduId::GetFolderItems, &resp, &command);

            assert_matches!(
                exec.run_until_stalled(&mut get_media_players_fut).expect("should be ready"),
                Ok(list) if list.len() == 1);
        }
        // Peer's available player info is updated.
        assert!(controller.peer.peer.read().available_players.contains_key(&1));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_file_system_items(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        // Set browsed player.
        set_browsed_player(&mut exec, &controller, &mut avctp_cmd_stream);

        let get_file_system_fut =
            controller.get_file_system_items(0, 5, AttributeRequestOption::GetAll(false));
        let mut get_file_system_fut = pin!(get_file_system_fut);

        exec.run_until_stalled(&mut get_file_system_fut).expect_pending("result not ready");
        let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
        // Ensure command params are correct.
        let params = decode_avctp_command(&command, PduId::GetFolderItems);
        let cmd =
            GetFolderItemsCommand::decode(&params).expect("should have received valid command");
        assert_matches!(cmd.scope(),
        Scope::MediaPlayerVirtualFilesystem => {
            assert_eq!(cmd.start_item(), 0);
                        assert_eq!(cmd.end_item(), 5);
                        assert_eq!(cmd.attribute_list().unwrap().len(), 0);
        });
        // Create mock response.
        let resp = GetFolderItemsResponse::new_success(1, vec![]);
        send_avctp_response(PduId::GetFolderItems, &resp, &command);

        let _ = exec.run_until_stalled(&mut get_file_system_fut).expect("should be ready");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_now_playing_items_failure(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        let get_now_playing_fut =
            controller.get_now_playing_items(0, 5, AttributeRequestOption::GetAll(true));
        let mut get_now_playing_fut = pin!(get_now_playing_fut);

        // Should fail since browsed player isn't set.
        assert_matches!(
            exec.run_until_stalled(&mut get_now_playing_fut).expect("should be done"),
            Err(_)
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_change_directory(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        set_browsed_player(&mut exec, &controller, &mut avctp_cmd_stream);

        let move_into_dir_fut = controller.change_directory(Some(2));
        let mut move_into_dir_fut = pin!(move_into_dir_fut);

        exec.run_until_stalled(&mut move_into_dir_fut).expect_pending("result not ready");
        let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
        // Ensure command params are correct.
        let params = decode_avctp_command(&command, PduId::ChangePath);
        let cmd = ChangePathCommand::decode(&params).expect("should have received valid command");
        assert_eq!(cmd.uid_counter(), UID_COUNTER);
        assert_eq!(cmd.folder_uid(), Some(&std::num::NonZeroU64::new(2).unwrap()));
        // Create mock response.
        let resp = ChangePathResponse::new_success(10);
        send_avctp_response(PduId::ChangePath, &resp, &command);

        assert_matches!(
        exec.run_until_stalled(&mut move_into_dir_fut).expect("result ready"),
        Ok(num_of_items) => {
            assert_eq!(num_of_items, 10);
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_get_item_attributes(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        set_browsed_player(&mut exec, &controller, &mut avctp_cmd_stream);

        let get_item_attributes_fut = controller.get_item_attributes(0xc0decafe);
        let mut get_item_attributes_fut = pin!(get_item_attributes_fut);

        let res = exec.run_until_stalled(&mut get_item_attributes_fut);
        let core::task::Poll::Pending = res else {
            panic!("Expected pending and got {res:?}");
        };
        let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
        // Ensure command params are correct.
        let params = decode_avctp_command(&command, PduId::GetItemAttributes);
        let cmd =
            GetItemAttributesCommand::decode(&params).expect("should have received valid command");
        assert_eq!(cmd.uid_counter(), UID_COUNTER);
        assert_eq!(cmd.uid(), 0xc0decafe);
        // Create mock response.
        let resp = vec![
            0x04, 0x05, 0x00, 0x00, 0x00, 0x01, 0x00, 0x6a, 0x00, 0x06, 0x47, 0x6c, 0x6f, 0x72,
            0x69, 0x61, 0x00, 0x00, 0x00, 0x02, 0x00, 0x6a, 0x00, 0x0b, 0x45, 0x61, 0x72, 0x6c,
            0x79, 0x20, 0x44, 0x6f, 0x6f, 0x72, 0x73, 0x00, 0x00, 0x00, 0x03, 0x00, 0x6a, 0x00,
            0x0f, 0x47, 0x6c, 0x6f, 0x72, 0x69, 0x61, 0x20, 0x2d, 0x20, 0x53, 0x69, 0x6e, 0x67,
            0x6c, 0x65, 0x00, 0x00, 0x00, 0x06, 0x00, 0x6a, 0x00, 0x04, 0x52, 0x6f, 0x63, 0x6b,
            0x00, 0x00, 0x00, 0x07, 0x00, 0x6a, 0x00, 0x06, 0x32, 0x37, 0x37, 0x39, 0x36, 0x36,
        ];

        send_avctp_response_raw(PduId::GetItemAttributes, resp, &command);

        assert_matches!(
            exec.run_until_stalled(&mut get_item_attributes_fut).expect("result ready"),
            Ok(_media_attributes)
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_play_item(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);
        set_browsed_player(&mut exec, &controller, &mut avctp_cmd_stream);

        // Test PlayFileSystemItem.
        let play_fut = controller.play_item(1, Scope::MediaPlayerVirtualFilesystem);
        let mut play_fut = pin!(play_fut);
        exec.run_until_stalled(&mut play_fut).expect_pending("result not ready");
        let command = exec
            .run_until_stalled(&mut avc_cmd_stream.try_next())
            .expect("should be ready")
            .unwrap()
            .expect("has valid command");
        // Ensure command params are correct.
        assert!(command.is_vendor_dependent());
        let (pdu_id, body) = decode_avc_vendor_command(&command).expect("should succeed");
        assert_eq!(pdu_id, PduId::PlayItem);
        let cmd = PlayItemCommand::decode(body).expect("can decode");
        assert_eq!(cmd.uid(), 1);
        assert_eq!(cmd.scope(), Scope::MediaPlayerVirtualFilesystem);
        assert_eq!(cmd.uid_counter(), UID_COUNTER);
        // Create mock response.
        let resp = PlayItemResponse::new(StatusCode::Success);
        let packet = resp.encode_packet().expect("unable to encode packets for event");
        let _ = command
            .send_response(bt_avctp::AvcResponseType::Accepted, &packet[..])
            .expect("should have succeeded");

        // Test PlayNowPlayingItem failure.
        let play_fut = controller.play_item(1, Scope::NowPlaying);
        let mut play_fut = pin!(play_fut);
        exec.run_until_stalled(&mut play_fut).expect_pending("result not ready");
        let command = exec
            .run_until_stalled(&mut avc_cmd_stream.try_next())
            .expect("should be ready")
            .unwrap()
            .expect("has valid command");
        // Ensure scope is correct (skip other param checks since they were
        // done in the above call).
        assert!(command.is_vendor_dependent());
        let (_, body) = decode_avc_vendor_command(&command).expect("should succeed");
        let cmd = PlayItemCommand::decode(body).expect("can decode");
        assert_eq!(cmd.scope(), Scope::NowPlaying);
        // Create mock response that results in failure.
        let resp = PlayItemResponse::new(StatusCode::InternalError);
        let packet = resp.encode_packet().expect("unable to encode packets for event");
        let _ = command
            .send_response(bt_avctp::AvcResponseType::Rejected, &packet[..])
            .expect("should have succeeded");

        assert_matches!(exec.run_until_stalled(&mut play_fut).expect("should be ready"), Err(_));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_media_attributes_truncates_oversized_values(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        let get_attrs_fut = controller.get_media_attributes();
        let mut get_attrs_fut = pin!(get_attrs_fut);
        exec.run_until_stalled(&mut get_attrs_fut).expect_pending("result not ready");

        let mut command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        assert!(command.is_vendor_dependent());
        let (pdu_id, _) = decode_avc_vendor_command(&command).expect("should succeed");
        assert_eq!(pdu_id, PduId::GetElementAttributes);

        // Build a GetElementAttributes response payload containing all 7 FIDL-mapped attributes,
        // each expanding beyond fidl_avrcp::MAX_ATTRIBUTE_VALUE_LENGTH (65,535 bytes).
        let mut payload = vec![7u8]; // 7 attributes
        let push_attr =
            |buf: &mut Vec<u8>, id: MediaAttributeId, charset: CharsetId, data: &[u8]| {
                buf.extend_from_slice(&u32::from(&id).to_be_bytes());
                buf.extend_from_slice(&charset.to_be_bytes());
                buf.extend_from_slice(&(u16::try_from(data.len()).unwrap()).to_be_bytes());
                buf.extend_from_slice(data);
            };
        // Title: ISO-8859-1 32,768 * 'é' -> 65,536 UTF-8 bytes -> 65,534 bytes
        push_attr(&mut payload, MediaAttributeId::Title, CharsetId::Iso8859_1, &vec![0xE9; 32_768]);
        // ArtistName: UTF-16BE 21,846 * '中' -> 65,538 UTF-8 bytes -> 65,535 bytes
        let cjk_be: Vec<u8> = std::iter::repeat_n([0x4E, 0x2D], 21_846).flatten().collect();
        push_attr(&mut payload, MediaAttributeId::ArtistName, CharsetId::Utf16be, &cjk_be);
        // AlbumName: UTF-16LE 'a' + 21,845 * '中' (43,692 wire bytes) -> 65,536 UTF-8 bytes -> 65,533 bytes
        let mut album_le = vec![0x61, 0x00];
        album_le.extend(std::iter::repeat_n([0x2D, 0x4E], 21_845).flatten());
        push_attr(&mut payload, MediaAttributeId::AlbumName, CharsetId::Utf16le, &album_le);
        // TrackNumber: invalid UTF-8 21,846 * 0xFF -> 65,538 UTF-8 bytes of U+FFFD -> 65,535 bytes
        push_attr(
            &mut payload,
            MediaAttributeId::TrackNumber,
            CharsetId::Utf8,
            &vec![0xFF; 21_846],
        );
        // TotalNumberOfTracks: UCS-2 "ab" + 21,845 * '中' (43,694 wire bytes) -> 65,537 UTF-8 bytes -> 65,534 bytes
        let mut total_tracks_ucs2 = vec![0x00, 0x61, 0x00, 0x62];
        total_tracks_ucs2.extend(std::iter::repeat_n([0x4E, 0x2D], 21_845).flatten());
        push_attr(
            &mut payload,
            MediaAttributeId::TotalNumberOfTracks,
            CharsetId::Ucs2,
            &total_tracks_ucs2,
        );
        // Genre: UTF-16 (no BOM, defaults BE) 21,846 * '中' -> 65,538 UTF-8 bytes -> 65,535 bytes
        push_attr(&mut payload, MediaAttributeId::Genre, CharsetId::Utf16, &cjk_be);
        // PlayingTime: ISO-8859-1 'a' + 32,768 * 'é' -> 65,537 UTF-8 bytes -> 65,535 bytes
        let mut playing_time = vec![b'a'];
        playing_time.extend(std::iter::repeat_n(0xE9, 32_768));
        push_attr(&mut payload, MediaAttributeId::PlayingTime, CharsetId::Iso8859_1, &playing_time);

        let fragments = RawVendorDependentPacket::new(
            AvcCommandType::Status,
            PduId::GetElementAttributes,
            &payload,
        )
        .encode_packets()
        .expect("fragmentation should succeed");
        for (i, fragment) in fragments.iter().enumerate() {
            command
                .send_response(bt_avctp::AvcResponseType::ImplementedStable, fragment)
                .expect("send fragment");
            drop(command);
            if i + 1 < fragments.len() {
                exec.run_until_stalled(&mut get_attrs_fut).expect_pending("awaiting continuation");
                command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
                let (cont_pdu, _) = decode_avc_vendor_command(&command).expect("decode cont");
                assert_eq!(cont_pdu, PduId::RequestContinuingResponse);
            } else {
                break;
            }
        }

        let attrs = exec
            .run_until_stalled(&mut get_attrs_fut)
            .expect("result ready")
            .expect("get_media_attributes should succeed");

        assert_eq!(attrs.title.as_deref().map(str::len), Some(65_534));
        assert_eq!(attrs.artist_name.as_deref().map(str::len), Some(65_535));
        assert_eq!(attrs.album_name.as_deref().map(str::len), Some(65_533));
        assert_eq!(attrs.track_number.as_deref().map(str::len), Some(65_535));
        assert_eq!(attrs.total_number_of_tracks.as_deref().map(str::len), Some(65_534));
        assert_eq!(attrs.genre.as_deref().map(str::len), Some(65_535));
        assert_eq!(attrs.playing_time.as_deref().map(str::len), Some(65_535));

        let _ = fidl::persist(&attrs).expect("FIDL encoding should succeed");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn browse_command_timeout_recovers(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (mut controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        {
            let get_players_fut = controller.get_media_player_items(0, 5, false);
            let mut get_players_fut = pin!(get_players_fut);
            exec.run_until_stalled(&mut get_players_fut).expect_pending("result not ready");

            // Read command on browse channel and hold it without replying.
            let _unanswered_cmd = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);

            exec.set_fake_time(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(500),
            ));
            let _ = exec.wake_expired_timers();
            exec.run_until_stalled(&mut get_players_fut).expect_pending("should still be pending");

            exec.set_fake_time(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_seconds(2),
            ));
            let _ = exec.wake_expired_timers();
            assert_matches!(
                exec.run_until_stalled(&mut get_players_fut)
                    .expect("timed-out browse command should finish"),
                Err(fidl_avrcp::BrowseControllerError::TimedOut)
            );
        }

        // Subsequent browse commands should still work once the peer responds.
        let get_players_fut = controller.get_media_player_items(0, 5, false);
        let mut get_players_fut = pin!(get_players_fut);
        exec.run_until_stalled(&mut get_players_fut).expect_pending("result not ready");
        let command = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);
        let resp = GetFolderItemsResponse::new_success(1, vec![]);
        send_avctp_response(PduId::GetFolderItems, &resp, &command);
        assert_matches!(
            exec.run_until_stalled(&mut get_players_fut).expect("follow-up should finish"),
            Ok(items) if items.is_empty()
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_player_application_settings_empty_attributes_list(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        let get_settings_fut = controller.get_player_application_settings(vec![]);
        let mut get_settings_fut = pin!(get_settings_fut);
        exec.run_until_stalled(&mut get_settings_fut).expect_pending("result not ready");

        let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        assert!(command.is_vendor_dependent());
        let (pdu_id, body) = decode_avc_vendor_command(&command).expect("should succeed");
        assert_eq!(pdu_id, PduId::ListPlayerApplicationSettingAttributes);
        let _ = ListPlayerApplicationSettingAttributesCommand::decode(body).expect("valid command");

        // Peer reports zero supported player application setting attributes.
        let response = ListPlayerApplicationSettingAttributesResponse::new(0, vec![])
            .encode_packet()
            .expect("should encode empty attributes response");
        let _ = command
            .send_response(bt_avctp::AvcResponseType::ImplementedStable, &response[..])
            .expect("should send response");

        assert_matches!(
            exec.run_until_stalled(&mut get_settings_fut).expect("should be ready"),
            Ok(PlayerApplicationSettings {
                equalizer: None,
                repeat_status_mode: None,
                shuffle_mode: None,
                scan_mode: None,
            })
        );

        // No further AVC commands should be sent when the peer lists zero attributes.
        exec.run_until_stalled(&mut avc_cmd_stream.try_next())
            .expect_pending("no further AVC commands expected");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn browse_commands_schedule_reconnect_when_disconnected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        enum BrowseCmd {
            GetFileSystemItems,
            GetNowPlayingItems,
            ChangeDirectory,
            PlayItem,
        }

        for cmd in [
            BrowseCmd::GetFileSystemItems,
            BrowseCmd::GetNowPlayingItems,
            BrowseCmd::ChangeDirectory,
            BrowseCmd::PlayItem,
        ] {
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

            let controller = Controller::new(peer.clone());

            // Reading the cached browsed player alone does not schedule a browse connection.
            assert_matches!(
                controller.get_browsed_player(),
                Err(fidl_avrcp::BrowseControllerError::RemoteNotConnected)
            );
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            {
                let mut next_request_fut = pin!(profile_server.next());
                exec.run_until_stalled(&mut next_request_fut)
                    .expect_pending("get_browsed_player must not schedule a browse connection");
            }

            // Calling a BrowseController command while disconnected returns RemoteNotConnected
            // and schedules an outgoing browse connection attempt.
            match cmd {
                BrowseCmd::GetFileSystemItems => {
                    let mut fut = pin!(controller.get_file_system_items(
                        0,
                        5,
                        AttributeRequestOption::GetAll(false),
                    ));
                    assert_matches!(
                        exec.run_until_stalled(&mut fut),
                        core::task::Poll::Ready(Err(
                            fidl_avrcp::BrowseControllerError::RemoteNotConnected
                        ))
                    );
                }
                BrowseCmd::GetNowPlayingItems => {
                    let mut fut = pin!(controller.get_now_playing_items(
                        0,
                        5,
                        AttributeRequestOption::GetAll(true),
                    ));
                    assert_matches!(
                        exec.run_until_stalled(&mut fut),
                        core::task::Poll::Ready(Err(
                            fidl_avrcp::BrowseControllerError::RemoteNotConnected
                        ))
                    );
                }
                BrowseCmd::ChangeDirectory => {
                    let mut fut = pin!(controller.change_directory(Some(2)));
                    assert_matches!(
                        exec.run_until_stalled(&mut fut),
                        core::task::Poll::Ready(Err(
                            fidl_avrcp::BrowseControllerError::RemoteNotConnected
                        ))
                    );
                }
                BrowseCmd::PlayItem => {
                    let mut fut =
                        pin!(controller.play_item(1, Scope::MediaPlayerVirtualFilesystem));
                    assert_matches!(
                        exec.run_until_stalled(&mut fut),
                        core::task::Poll::Ready(Err(
                            fidl_avrcp::BrowseControllerError::RemoteNotConnected
                        ))
                    );
                }
            }
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            let mut connect_fut = pin!(profile_server.expect_connect_request());
            let _browse_remote = exec
                .run_until_stalled(&mut connect_fut)
                .expect("expected outgoing browse connect request")
                .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
                .accept_with_transport(transport);
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            assert!(peer.is_browse_connected());
        }
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn browse_commands_respect_control_backoff_when_disconnected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        #[derive(Copy, Clone)]
        enum BrowseCmd {
            GetFileSystemItems,
            GetNowPlayingItems,
            ChangeDirectory,
            PlayItem,
        }

        async fn send_browse_cmd(
            controller: &Controller,
            cmd: BrowseCmd,
        ) -> Result<(), fidl_avrcp::BrowseControllerError> {
            match cmd {
                BrowseCmd::GetFileSystemItems => controller
                    .get_file_system_items(0, 5, AttributeRequestOption::GetAll(false))
                    .await
                    .map(|_| ()),
                BrowseCmd::GetNowPlayingItems => controller
                    .get_now_playing_items(0, 5, AttributeRequestOption::GetAll(true))
                    .await
                    .map(|_| ()),
                BrowseCmd::ChangeDirectory => {
                    controller.change_directory(Some(2)).await.map(|_| ())
                }
                BrowseCmd::PlayItem => {
                    controller.play_item(1, Scope::MediaPlayerVirtualFilesystem).await
                }
            }
        }

        for cmd in [
            BrowseCmd::GetFileSystemItems,
            BrowseCmd::GetNowPlayingItems,
            BrowseCmd::ChangeDirectory,
            BrowseCmd::PlayItem,
        ] {
            let (profile_proxy, mut profile_server) = TestProfileServer::create_endpoints();
            let peer = RemotePeerHandle::spawn_peer(
                PeerId(0x2),
                Arc::new(TargetDelegate::new()),
                profile_proxy,
            );
            peer.set_target_descriptor(AvrcpService::Target {
                features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
                psm: Psm::AVCTP,
                protocol_version: AvrcpProtocolVersion(1, 6),
            });

            let controller = Controller::new(peer.clone());

            // Fail one outbound control connect to enter the [0.5 s, 1 s] back-off window.
            assert_matches!(
                exec.run_until_stalled(&mut pin!(controller.get_play_status())),
                Poll::Ready(Err(Error::RemoteNotFound))
            );
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            {
                let mut connect_fut = pin!(profile_server.expect_connect_request());
                exec.run_until_stalled(&mut connect_fut)
                    .expect("expected outgoing control connect request")
                    .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
                    .reject(ErrorCode::Failed);
            }
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            let failure_time = exec.now();

            // Calling a browse command inside the minimum cooldown (499 ms < 500 ms) must not
            // reset back-off, schedule an outbound control connect, or queue a browse attempt.
            exec.set_fake_time(failure_time + zx::MonotonicDuration::from_millis(499));
            let _ = exec.wake_expired_timers();
            assert_matches!(
                exec.run_until_stalled(&mut pin!(send_browse_cmd(&controller, cmd))),
                Poll::Ready(Err(fidl_avrcp::BrowseControllerError::RemoteNotConnected))
            );
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            {
                let lock = peer.peer.read();
                assert_eq!(lock.control_connect_backoff.consecutive_failures, 1);
                assert!(lock.control_connect_backoff.remaining(exec.now()).is_some());
                assert!(!lock.attempt_control_connection);
                assert!(!lock.attempt_browse_connection);
            }
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            {
                let mut next_request_fut = pin!(profile_server.next());
                exec.run_until_stalled(&mut next_request_fut)
                    .expect_pending("browse command must stay suppressed during control back-off");
            }

            // Once the full 1 s back-off expires, the same browse command may schedule control
            // followed by browse reconnection.
            let after_cooldown = failure_time + zx::MonotonicDuration::from_seconds(1);
            if exec.now() < after_cooldown {
                exec.set_fake_time(after_cooldown);
                let _ = exec.wake_expired_timers();
            }
            assert_matches!(
                exec.run_until_stalled(&mut pin!(send_browse_cmd(&controller, cmd))),
                Poll::Ready(Err(fidl_avrcp::BrowseControllerError::RemoteNotConnected))
            );
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            let _control_remote = {
                let mut connect_fut = pin!(profile_server.expect_connect_request());
                exec.run_until_stalled(&mut connect_fut)
                    .expect("expected outgoing control connect request after back-off")
                    .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
                    .accept_with_transport(transport)
            };
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            assert!(peer.is_control_connected());

            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            let _browse_remote = {
                let mut connect_fut = pin!(profile_server.expect_connect_request());
                exec.run_until_stalled(&mut connect_fut)
                    .expect("expected outgoing browse connect request after control connect")
                    .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
                    .accept_with_transport(transport)
            };
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            assert!(peer.is_browse_connected());
        }
    }

    #[fuchsia::test]
    fn peer_error_to_browse_controller_error() {
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::PacketError(
                PacketError::InvalidMessage
            )),
            fidl_avrcp::BrowseControllerError::PacketEncoding
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::AvctpError(bt_avctp::Error::Timeout)),
            fidl_avrcp::BrowseControllerError::TimedOut
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::AvctpError(
                bt_avctp::Error::PeerDisconnected
            )),
            fidl_avrcp::BrowseControllerError::RemoteNotConnected
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::AvctpError(bt_avctp::Error::PeerWrite(
                zx::Status::PEER_CLOSED
            ))),
            fidl_avrcp::BrowseControllerError::RemoteNotConnected
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::AvctpError(bt_avctp::Error::PeerWrite(
                zx::Status::SHOULD_WAIT
            ))),
            fidl_avrcp::BrowseControllerError::ProtocolError
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::AvctpError(
                bt_avctp::Error::InvalidHeader
            )),
            fidl_avrcp::BrowseControllerError::ProtocolError
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::RemoteNotFound),
            fidl_avrcp::BrowseControllerError::RemoteNotConnected
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::CommandNotSupported),
            fidl_avrcp::BrowseControllerError::CommandNotImplemented
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::CommandFailed),
            fidl_avrcp::BrowseControllerError::CommandRejected
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::ConnectionFailure(format_err!(
                "connect failed"
            ))),
            fidl_avrcp::BrowseControllerError::ConnectionError
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::UnexpectedResponse),
            fidl_avrcp::BrowseControllerError::CommandUnexpected
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::TargetBound),
            fidl_avrcp::BrowseControllerError::UnknownFailure
        );
        assert_eq!(
            fidl_avrcp::BrowseControllerError::from(Error::GenericError(format_err!("other"))),
            fidl_avrcp::BrowseControllerError::UnknownFailure
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_send_raw_vendor_command(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (controller, remote_avc_peer, remote_avctp_peer) = set_up(transport);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        expect_outgoing_commands(&mut exec, &mut avc_cmd_stream, &mut avctp_cmd_stream);

        let cases = [
            (
                AvcCommandType::Control,
                AvcResponseType::Accepted,
                PduId::SetAbsoluteVolume,
                &[0x42u8][..],
                &[0x42u8][..],
            ),
            (
                AvcCommandType::Status,
                AvcResponseType::ImplementedStable,
                PduId::GetPlayStatus,
                &[][..],
                &[0x00, 0x01, 0x02, 0x03][..],
            ),
            (
                AvcCommandType::Notify,
                AvcResponseType::Interim,
                PduId::RegisterNotification,
                &[0x01, 0x00, 0x00, 0x00, 0x00][..],
                &[0x01, 0x02][..],
            ),
        ];

        for (command_type, response_type, pdu_id, payload, expected_response) in cases {
            let raw_fut =
                controller.send_raw_vendor_command(command_type, u8::from(&pdu_id), payload);
            let mut raw_fut = pin!(raw_fut);
            exec.run_until_stalled(&mut raw_fut).expect_pending("awaiting response");

            let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert!(command.is_vendor_dependent());
            assert_eq!(command.avc_header().packet_type(), AvcPacketType::Command(command_type));
            let (received_pdu_id, received_body) =
                decode_avc_vendor_command(&command).expect("valid vendor command");
            assert_eq!(received_pdu_id, pdu_id);
            assert_eq!(received_body, payload);

            let resp_packet =
                RawVendorDependentPacket::new(command_type, pdu_id, expected_response)
                    .encode_packet()
                    .expect("encode response");
            command.send_response(response_type, &resp_packet[..]).expect("send response");

            let result = exec.run_until_stalled(&mut raw_fut).expect("should be ready");
            assert_matches!(result, Ok(response) if response == expected_response);
        }
    }
}
