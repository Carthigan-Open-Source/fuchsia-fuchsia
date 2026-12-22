// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_avctp::{
    AvcCommandResponse, AvcCommandType, AvcPeer, AvcResponseType, AvctpPeer, Error as AvctpError,
};
use derivative::Derivative;
use fidl_fuchsia_bluetooth as fidl_bt;
use fidl_fuchsia_bluetooth_bredr as bredr;
use fuchsia_async::{self as fasync, TimeoutExt};
use fuchsia_bluetooth::profile::Psm;
use fuchsia_bluetooth::types::{Channel, PeerId};
use fuchsia_inspect::Property;
use fuchsia_inspect_derive::{AttachError, Inspect};
use fuchsia_sync::RwLock;
use futures::Future;
use futures::channel::mpsc;
use futures::stream::StreamExt;
use log::{debug, error, info, trace, warn};
use packet_encoding::{Decodable, Encodable};
use std::collections::{HashMap, HashSet};
use std::mem::{Discriminant, discriminant};
use std::num::NonZeroU16;
use std::sync::Arc;
use std::task::Waker;

mod controller;
mod handlers;
mod inspect;
mod tasks;

use crate::metrics::MetricsNode;
use crate::packets::*;
use crate::peer_manager::TargetDelegate;
use crate::types::{PeerError as Error, StateChangeListener};
use fuchsia_bluetooth::profile::avrcp::AvrcpService;

pub use controller::{
    Controller, ControllerEvent, ControllerEventStream, PositionChangeSubscription,
};
use controller::{ControllerEventSender, controller_event_channel};
pub use handlers::ControlChannelHandler;
pub use handlers::browse_channel::BrowseChannelHandler;
use inspect::{LoggedCommand, RemotePeerInspect};

/// The minimum amount of time to wait before establishing an AVCTP connection.
/// This is used during connection establishment when both devices attempt to establish
/// a connection at the same time.
/// See AVRCP 1.6.2, Section 4.1.1 for more details.
const MIN_CONNECTION_EST_TIME: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(100);

/// The maximum amount of time to wait before establishing an AVCTP connection.
/// This is used during connection establishment when both devices attempt to establish
/// a connection at the same time.
/// See AVRCP 1.6.2, Section 4.1.1 for more details.
pub(crate) const MAX_CONNECTION_EST_TIME: zx::MonotonicDuration =
    zx::MonotonicDuration::from_millis(1000);

/// Arbitrary threshold amount of time used to determine if two connections were
/// established at "the same time".
/// This was chosen in between the `MIN_CONNECTION_EST_TIME` and `MAX_CONNECTION_EST_TIME`
/// to account for radio delay and other factors that impede connection establishment.
const CONNECTION_THRESHOLD: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(750);

/// Initial exponential back-off delay after a failed outbound AVCTP control connection attempt.
const INITIAL_CONTROL_RECONNECT_BACKOFF: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(1);

/// Maximum exponential back-off delay between failed outbound AVCTP control connection attempts.
const MAX_CONTROL_RECONNECT_BACKOFF: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(60);

/// Minimum outbound SDU size for the AVCTP Browsing Channel, per AVRCP 1.6.2
/// Section 9.3.4.1, which requires a 335-byte minimum browsing MTU.
///
/// `bt-avrcp` enforces this floor on TX via [`Channel::max_tx_size`] because
/// `fuchsia.bluetooth.bredr/Channel` only exposes the negotiated max TX SDU
/// size. The local RX MTU is configured by L2CAP to the stack maximum when
/// `ChannelParameters::max_rx_packet_size` is left unset.
pub(crate) const MIN_BROWSE_TX_SDU_SIZE: usize = 335;

/// Maximum time to wait for a response to an outgoing vendor-dependent or browse command.
/// Set to 2x `T_MTP` (1000ms, AVRCP 1.6.2 Section 15) to accommodate sniff-mode exit and
/// link retransmissions while preventing unresponsive peers from wedging controllers or
/// leaking AVCTP transaction labels.
const COMMAND_RESPONSE_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(2);

/// Minimum valid playback interval in seconds for `RegisterNotification(EventPlaybackPosChanged)`.
/// See AVRCP 1.6.2 Section 6.7.2.
const MIN_PLAYBACK_POS_INTERVAL_SECS: u32 = 1;
#[derive(PartialEq)]
pub enum PeerChannelState<T> {
    Connected(Arc<T>),
    Connecting,
    Disconnected,
}

impl<T> std::fmt::Debug for PeerChannelState<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connected(_) => write!(f, "Connected"),
            Self::Connecting => write!(f, "Connecting"),
            Self::Disconnected => write!(f, "Disconnected"),
        }
    }
}

pub struct PeerChannel<T> {
    /// The state of this channel.
    state: PeerChannelState<T>,
    inspect: fuchsia_inspect::StringProperty,
}

impl<T> std::fmt::Debug for PeerChannel<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerChannel").field("state", &self.state).finish()
    }
}

impl<T> PeerChannel<T> {
    pub fn connected(&mut self, channel: Arc<T>) {
        self.state = PeerChannelState::Connected(channel);
        self.inspect.set("Connected");
    }

    pub fn connecting(&mut self) {
        self.state = PeerChannelState::Connecting;
        self.inspect.set("Connecting");
    }

    pub fn is_connecting(&self) -> bool {
        matches!(self.state, PeerChannelState::Connecting)
    }

    pub fn is_disconnected(&self) -> bool {
        matches!(self.state, PeerChannelState::Disconnected)
    }

    pub fn disconnect(&mut self) {
        self.state = PeerChannelState::Disconnected;
        self.inspect.set("Disconnected");
    }

    pub fn state(&self) -> &PeerChannelState<T> {
        &self.state
    }

    pub fn connection(&self) -> Option<&Arc<T>> {
        match &self.state {
            PeerChannelState::Connected(t) => Some(t),
            _ => None,
        }
    }
}

impl<T> Default for PeerChannel<T> {
    fn default() -> Self {
        Self {
            state: PeerChannelState::Disconnected,
            inspect: fuchsia_inspect::StringProperty::default(),
        }
    }
}

impl<T> Inspect for &mut PeerChannel<T> {
    fn iattach(
        self,
        parent: &fuchsia_inspect::Node,
        name: impl AsRef<str>,
    ) -> Result<(), AttachError> {
        self.inspect = parent.create_string(name.as_ref(), "Disconnected");
        Ok(())
    }
}

/// Tracks per-peer exponential back-off for outbound AVCTP control channel connections.
#[derive(Debug, Default)]
struct ControlConnectBackoff {
    consecutive_failures: u32,
    next_allowed_connect: Option<fasync::MonotonicInstant>,
}

impl ControlConnectBackoff {
    /// Base (pre-jitter) back-off delay for `consecutive_failures`:
    /// `1s, 2s, 4s, 8s, 16s, 32s, 60s, ...`.
    fn base_delay(consecutive_failures: u32) -> zx::MonotonicDuration {
        if consecutive_failures == 0 {
            return zx::MonotonicDuration::ZERO;
        }
        let shift = (consecutive_failures - 1).min(i64::BITS - 2);
        let multiplier = 1i64 << shift;
        let nanos = INITIAL_CONTROL_RECONNECT_BACKOFF
            .into_nanos()
            .saturating_mul(multiplier)
            .min(MAX_CONTROL_RECONNECT_BACKOFF.into_nanos());
        zx::MonotonicDuration::from_nanos(nanos)
    }

    /// Records a failed outbound control connection attempt at `now` and schedules the next
    /// allowed attempt with equal jitter in `[base/2, base]`.
    fn record_failure(&mut self, now: fasync::MonotonicInstant) -> zx::MonotonicDuration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let base_nanos = Self::base_delay(self.consecutive_failures).into_nanos();
        let min_nanos = base_nanos / 2;
        let delay = zx::MonotonicDuration::from_nanos(rand::random_range(min_nanos..=base_nanos));
        self.next_allowed_connect = Some(now + delay);
        delay
    }

    /// Returns the remaining back-off duration at `now`, or `None` if an outbound attempt is
    /// allowed.
    fn remaining(&self, now: fasync::MonotonicInstant) -> Option<zx::MonotonicDuration> {
        self.next_allowed_connect.filter(|&deadline| now < deadline).map(|deadline| deadline - now)
    }

    /// Clears back-off state after a control connection is established, the peer is rediscovered,
    /// or an explicit client session requests a connection.
    fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.next_allowed_connect = None;
    }
}

#[derive(Copy, Clone, Debug)]
pub enum AVCTPConnectionType {
    Control,
    Browse,
}

impl AVCTPConnectionType {
    pub fn psm(
        &self,
        controller_desc: &Option<AvrcpService>,
        target_desc: &Option<AvrcpService>,
    ) -> Psm {
        match self {
            AVCTPConnectionType::Control => match (target_desc, controller_desc) {
                (Some(AvrcpService::Target { psm, .. }), None) => *psm,
                (None, Some(AvrcpService::Controller { psm, .. })) => *psm,
                _ => {
                    info!("PSM for undiscovered peer, defaulting to PSM_AVCTP");
                    Psm::AVCTP
                }
            },
            AVCTPConnectionType::Browse => Psm::AVCTP_BROWSE,
        }
    }

    /// Get the the correct L2cap ChannelParameters for this connection type.
    /// (basic for control, enhanced retransmission for browsing)
    pub fn parameters(&self) -> fidl_bt::ChannelParameters {
        match self {
            AVCTPConnectionType::Control => fidl_bt::ChannelParameters::default(),
            AVCTPConnectionType::Browse => fidl_bt::ChannelParameters {
                channel_mode: Some(fidl_bt::ChannelMode::EnhancedRetransmission),
                ..Default::default()
            },
        }
    }

    // Return the L2CAP channel parameters appropriate for this connection, given the discovered
    // descriptors.
    pub fn connect_parameters(
        &self,
        controller_desc: &Option<AvrcpService>,
        target_desc: &Option<AvrcpService>,
    ) -> bredr::ConnectParameters {
        bredr::ConnectParameters::L2cap(bredr::L2capParameters {
            psm: Some(self.psm(controller_desc, target_desc).into()),
            parameters: Some(self.parameters()),
            ..Default::default()
        })
    }
}

/// Represents a browsable player where browse channel commands are routed to.
#[allow(unused)]
#[derive(Clone, Debug)]
pub struct BrowsablePlayer {
    player_id: u16,
    // If the browsable player is not database aware, uid_counter will be none.
    uid_counter: Option<NonZeroU16>,
    // Number of items in the current folder.
    num_items: u32,
    sub_folders: Vec<String>,
}

impl BrowsablePlayer {
    fn new(player_id: u16, params: SetBrowsedPlayerResponseParams) -> Self {
        BrowsablePlayer {
            player_id,
            uid_counter: params.uid_counter().try_into().ok(),
            num_items: params.num_items(),
            sub_folders: params.folder_names(),
        }
    }

    fn uid_counter(&self) -> u16 {
        self.uid_counter.map_or(0, Into::into)
    }
}

/// Categorizes an outbound L2CAP connection failure.
#[derive(Copy, Clone, Debug)]
enum ConnectError {
    /// The Profile FIDL call or channel conversion failed; reset connections unconditionally.
    Fatal,
    /// The peer or BR/EDR stack rejected the connection; only reset if still connecting.
    Protocol,
}

/// Behavior when scheduling an outbound connection while reconnect back-off may be active.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BackoffBehavior {
    /// Wait out any active back-off window before reconnecting (command-driven paths).
    Wait,
    /// Reset any stale back-off and attempt to connect immediately (explicit client session
    /// setup).
    Reset,
}

/// Internal object to manage a remote peer
#[derive(Derivative)]
#[derivative(Debug)]
struct RemotePeer {
    peer_id: PeerId,

    /// Contains the remote peer's target profile.
    target_descriptor: Option<AvrcpService>,

    /// Contains the remote peer's controller profile.
    controller_descriptor: Option<AvrcpService>,

    /// Control channel to the remote device.
    control_channel: PeerChannel<AvcPeer>,

    /// Browse channel to the remote device.
    browse_channel: PeerChannel<AvctpPeer>,

    /// Profile service. Used by RemotePeer to make outgoing L2CAP connections.
    profile_proxy: bredr::ProfileProxy,

    /// All stream listeners obtained by any `Controller`s around this peer that are listening for
    /// connection events from this peer.
    connection_listeners: Vec<mpsc::UnboundedSender<(AVCTPConnectionType, bool)>>,

    /// All stream listeners obtained by any `Controller`s around this peer that are listening for
    /// events from this peer.
    controller_listeners: Vec<ControllerEventSender>,

    /// Processes commands received as AVRCP target and holds state for continuations and requested
    /// notifications for the control channel.
    control_command_handler: ControlChannelHandler,

    /// Processes commands received as AVRCP target over the browse channel.
    browse_command_handler: BrowseChannelHandler,

    /// Used to signal state changes and to notify and wake the state change observer currently
    /// processing this peer.
    state_change_listener: StateChangeListener,

    /// Set true to let the state watcher know that it should attempt to make
    /// outgoing l2cap connection to the peer for control channel. Set to false
    /// after a failed connection attempt so that we don't attempt to connect
    /// again immediately.
    attempt_control_connection: bool,

    /// Set true to let the state watcher know that it should attempt to make an
    /// outgoing L2CAP connection to the peer for the browse channel once the
    /// control channel is connected. Remains false until browsing is explicitly
    /// requested (or preserved across a connection collision), and is reset to
    /// false when an attempt starts, succeeds, or fails.
    attempt_browse_connection: bool,

    /// Set true to let the state watcher know that any outstanding `control_channel` processing
    /// tasks should be canceled and state cleaned up. Set to false after successfully canceling
    /// the tasks.
    cancel_control_task: bool,

    /// Set true to let the state watcher know that any outstanding `browse_channel` processing
    /// tasks should be canceled and state cleaned up. Set to false after successfully canceling
    /// the tasks.
    cancel_browse_task: bool,

    /// The timestamp of the last known control connection. Used to resolve simultaneous control
    /// channel connections.
    last_control_connected_time: Option<fasync::MonotonicInstant>,

    /// The timestamp of the last known browse connection. Used to resolve simultaneous browse
    /// channel connections.
    last_browse_connected_time: Option<fasync::MonotonicInstant>,

    /// Per-peer exponential back-off for failed outbound AVCTP control connections.
    control_connect_backoff: ControlConnectBackoff,

    /// Most recent notification values from the peer. Used to notify new controller listeners to
    /// the current state of the peer.
    notification_cache: HashMap<Discriminant<ControllerEvent>, ControllerEvent>,

    /// Active `TRACK_POS` notification interval subscriptions (in seconds) keyed by unique
    /// subscriber ID.
    position_change_subscriptions: HashMap<u64, u32>,

    /// Monotonically increasing ID generator for `position_change_subscriptions`.
    next_position_change_subscriber_id: u64,

    /// Waker registered when `EventPlaybackPosChanged` notification streaming is parked waiting
    /// for a client to subscribe to `TRACK_POS`.
    position_change_waker: Option<Waker>,

    // Information about the browsable player that is currently set, if any.
    browsable_player: Option<BrowsablePlayer>,

    // Available players.
    available_players: HashMap<u16, MediaPlayerItem>,

    /// The inspect node for this peer.
    #[derivative(Debug = "ignore")]
    inspect: RemotePeerInspect,
}

impl Inspect for &mut RemotePeer {
    fn iattach(
        self,
        parent: &fuchsia_inspect::Node,
        name: impl AsRef<str>,
    ) -> Result<(), AttachError> {
        self.inspect.iattach(parent, name.as_ref())?;
        self.control_channel.iattach(&self.inspect.node(), "control")?;
        self.browse_channel.iattach(&self.inspect.node(), "browse")?;
        Ok(())
    }
}

impl RemotePeer {
    fn new(
        peer_id: PeerId,
        target_delegate: Arc<TargetDelegate>,
        profile_proxy: bredr::ProfileProxy,
    ) -> RemotePeer {
        Self {
            peer_id: peer_id.clone(),
            target_descriptor: None,
            controller_descriptor: None,
            control_channel: PeerChannel::default(),
            browse_channel: PeerChannel::default(),
            connection_listeners: Vec::new(),
            controller_listeners: Vec::new(),
            profile_proxy,
            control_command_handler: ControlChannelHandler::new(target_delegate.clone()),
            browse_command_handler: BrowseChannelHandler::new(target_delegate),
            state_change_listener: StateChangeListener::new(),
            attempt_control_connection: false,
            attempt_browse_connection: false,
            cancel_control_task: false,
            cancel_browse_task: false,
            last_control_connected_time: None,
            last_browse_connected_time: None,
            control_connect_backoff: ControlConnectBackoff::default(),
            notification_cache: HashMap::new(),
            position_change_subscriptions: HashMap::new(),
            next_position_change_subscriber_id: 0,
            position_change_waker: None,
            browsable_player: None,
            available_players: HashMap::new(),
            inspect: RemotePeerInspect::new(peer_id),
        }
    }

    fn id(&self) -> PeerId {
        self.peer_id
    }

    fn inspect(&self) -> &RemotePeerInspect {
        &self.inspect
    }

    /// Returns true if this peer is considered discovered, i.e. has service descriptors for
    /// either controller or target.
    fn discovered(&self) -> bool {
        self.target_descriptor.is_some() || self.controller_descriptor.is_some()
    }

    /// Caches the current value of this controller notification event for future controller event
    /// listeners and forwards the event to current controller listeners.
    fn handle_new_controller_notification_event(&mut self, event: ControllerEvent) {
        let _ = self.notification_cache.insert(discriminant(&event), event.clone());
        self.controller_listeners.retain(|sender| sender.send(event.clone()));
    }

    /// Returns the minimum subscribed `TRACK_POS` interval in seconds (clamped to at least
    /// `MIN_PLAYBACK_POS_INTERVAL_SECS`), or `None` if no clients are subscribed.
    fn coalesced_position_change_interval(&self) -> Option<u32> {
        self.position_change_subscriptions
            .values()
            .copied()
            .min()
            .map(|interval| interval.max(MIN_PLAYBACK_POS_INTERVAL_SECS))
    }

    fn clear_cached_playback_position(&mut self) {
        let _ =
            self.notification_cache.remove(&discriminant(&ControllerEvent::PlaybackPosChanged(0)));
    }

    fn cached_playback_position(&self) -> Option<u32> {
        match self.notification_cache.get(&discriminant(&ControllerEvent::PlaybackPosChanged(0))) {
            Some(ControllerEvent::PlaybackPosChanged(pos)) => Some(*pos),
            _ => None,
        }
    }

    fn register_position_change_waker(&mut self, waker: &Waker) {
        match &mut self.position_change_waker {
            Some(existing) => existing.clone_from(waker),
            None => self.position_change_waker = Some(waker.clone()),
        }
    }

    fn clear_position_change_waker(&mut self) {
        self.position_change_waker = None;
    }

    fn add_position_change_subscription(&mut self, interval_secs: u32) -> (u64, Option<Waker>) {
        let id = self.next_position_change_subscriber_id;
        self.next_position_change_subscriber_id += 1;
        let _ = self.position_change_subscriptions.insert(id, interval_secs);
        (id, self.position_change_waker.take())
    }

    fn update_position_change_subscription(
        &mut self,
        id: u64,
        interval_secs: u32,
    ) -> Option<Waker> {
        let _ = self.position_change_subscriptions.insert(id, interval_secs);
        self.position_change_waker.take()
    }

    fn remove_position_change_subscription(&mut self, id: u64) {
        let _ = self.position_change_subscriptions.remove(&id);
    }

    /// Forwards the connection event to current listeners queues.
    fn handle_new_connection_event(&mut self, type_: AVCTPConnectionType, connected: bool) {
        // Remove all the dead listeners from the list.
        self.connection_listeners.retain(|i| !i.is_closed());
        for sender in self.connection_listeners.iter_mut() {
            if let Err(send_error) = sender.unbounded_send((type_, connected)) {
                warn!(
                    "Error sending event to listener for peer {}: {:?}",
                    self.peer_id, send_error
                );
            }
        }
    }

    fn control_connected(&self) -> bool {
        self.control_channel.connection().is_some()
    }

    fn browse_connected(&self) -> bool {
        self.browse_channel.connection().is_some()
    }

    /// Reset control channel.
    fn reset_control_connection(&mut self, attempt_reconnection: bool) {
        info!(
            "Resetting control connection peer {}, will {}attempt to reconnect",
            self.peer_id,
            if attempt_reconnection { "" } else { "not " }
        );
        self.notification_cache.clear();
        self.position_change_waker = None;
        self.control_command_handler.reset();
        self.cancel_control_task = true;
        self.control_channel.disconnect();
        self.last_control_connected_time = None;
        self.handle_new_connection_event(AVCTPConnectionType::Control, false);

        self.attempt_control_connection = attempt_reconnection;
        self.wake_state_watcher();
    }

    /// Reset browse channel.
    fn reset_browse_connection(&mut self, attempt_reconnection: bool) {
        info!(
            "Resetting browse connection peer {}, will {}attempt to reconnect",
            self.peer_id,
            if attempt_reconnection { "" } else { "not " }
        );
        self.browse_command_handler.reset();
        self.browsable_player = None;
        self.cancel_browse_task = true;
        self.browse_channel.disconnect();
        self.last_browse_connected_time = None;
        self.handle_new_connection_event(AVCTPConnectionType::Browse, false);

        self.attempt_browse_connection = attempt_reconnection;
        self.wake_state_watcher();
    }

    /// Reset both browse and control channels.
    ///
    /// If `attempt_reconnection` is true, `state_watcher` will attempt to make an outgoing
    /// control connection when woken, and will also reconnect the browse channel if it was
    /// already connected, connecting, or requested.
    fn reset_connections(&mut self, attempt_reconnection: bool) {
        let reconnect_browse = attempt_reconnection
            && (self.browse_connected()
                || self.browse_channel.is_connecting()
                || self.attempt_browse_connection);
        self.reset_browse_connection(reconnect_browse);
        self.reset_control_connection(attempt_reconnection);
    }

    /// Initiates an outbound L2CAP connection request for `conn_type`.
    /// Transitions the control channel to `Connecting` (browse enters `Connecting` when
    /// `state_watcher` schedules the browse attempt) and returns a future resolving to the
    /// established [`Channel`], or `None` if the channel is not ready to connect.
    fn connect(
        &mut self,
        conn_type: AVCTPConnectionType,
    ) -> Option<impl Future<Output = Result<Channel, ConnectError>> + use<>> {
        match conn_type {
            AVCTPConnectionType::Control => {
                if !self.control_channel.is_disconnected() {
                    return None;
                }
                self.control_channel.connecting();
            }
            AVCTPConnectionType::Browse => {
                if !self.browse_channel.is_connecting() || !self.control_connected() {
                    return None;
                }
            }
        }

        let params =
            conn_type.connect_parameters(&self.controller_descriptor, &self.target_descriptor);
        let peer_id = self.peer_id;
        let proxy = self.profile_proxy.clone();
        Some(async move {
            match proxy.connect(&peer_id.into(), &params).await {
                Err(fidl_err) => {
                    warn!("Profile service connect error for {peer_id}: {fidl_err:?}");
                    Err(ConnectError::Fatal)
                }
                Ok(Ok(channel)) => channel.try_into().map_err(|e| {
                    error!("Can't make peer {peer_id} channel: {e:?}");
                    ConnectError::Fatal
                }),
                Ok(Err(e)) => {
                    error!(e:?, peer_id:%; "Couldn't connect to peer for {conn_type:?}");
                    Err(ConnectError::Protocol)
                }
            }
        })
    }

    /// Called when outgoing L2CAP connection was successfully established.
    fn connected(&mut self, conn_type: AVCTPConnectionType, channel: Channel) {
        // Set up the appropriate connections. If an incoming l2cap connection
        // was made while we were making an outgoing one, reset the channel(s).
        match conn_type {
            AVCTPConnectionType::Control => {
                if self.control_channel.is_connecting() {
                    let peer = AvcPeer::new(channel);
                    return self.set_control_connection(peer);
                }
                self.reset_connections(true)
            }
            AVCTPConnectionType::Browse => {
                if channel.max_tx_size() < MIN_BROWSE_TX_SDU_SIZE {
                    warn!(
                        peer_id:% = self.peer_id,
                        max_tx_size = channel.max_tx_size();
                        "Outgoing browse channel max TX SDU size is below minimum {MIN_BROWSE_TX_SDU_SIZE}, disconnecting"
                    );
                    return self
                        .connect_failed(AVCTPConnectionType::Browse, ConnectError::Protocol);
                }
                if self.browse_channel.is_connecting() {
                    return self.set_browse_connection(channel);
                }
                if self.browse_connected() {
                    self.reset_browse_connection(true);
                }
            }
        }
    }

    /// Schedules an outbound control connection if the control channel is disconnected, applying
    /// `backoff_behavior` to any active exponential back-off.
    fn schedule_control_connection(&mut self, backoff_behavior: BackoffBehavior) {
        if !self.control_channel.is_disconnected() {
            return;
        }
        match backoff_behavior {
            BackoffBehavior::Wait => {
                let now = fasync::MonotonicInstant::now();
                if let Some(remaining) = self.control_connect_backoff.remaining(now) {
                    debug!(
                        peer_id:% = self.peer_id,
                        remaining_ms = remaining.into_millis(),
                        consecutive_failures = self.control_connect_backoff.consecutive_failures;
                        "Suppressing outbound AVRCP control reconnect during back-off"
                    );
                    return;
                }
            }
            BackoffBehavior::Reset => self.control_connect_backoff.reset(),
        }
        self.attempt_control_connection = true;
        self.wake_state_watcher();
    }

    /// Called when outgoing L2CAP connection was not established successfully.
    /// `ConnectError::Fatal` resets connections unconditionally; `ConnectError::Protocol`
    /// only resets if the channel is still in `Connecting` state.
    fn connect_failed(&mut self, conn_type: AVCTPConnectionType, error: ConnectError) {
        self.inspect().metrics().connection_error();
        let always_reset = matches!(error, ConnectError::Fatal);
        match conn_type {
            AVCTPConnectionType::Control => {
                if always_reset || self.control_channel.is_connecting() {
                    let delay = self
                        .control_connect_backoff
                        .record_failure(fasync::MonotonicInstant::now());
                    info!(
                        peer_id:% = self.peer_id,
                        consecutive_failures = self.control_connect_backoff.consecutive_failures,
                        backoff_ms = delay.into_millis();
                        "Backing off outbound AVRCP control reconnects after failure"
                    );
                    self.reset_connections(false)
                }
            }
            AVCTPConnectionType::Browse => {
                if always_reset || self.browse_channel.is_connecting() {
                    self.reset_browse_connection(false)
                }
            }
        }
    }

    fn control_connection(&mut self) -> Result<Arc<AvcPeer>, Error> {
        // If we are not connected, try to reconnect unless currently in back-off.
        if !self.control_connected() {
            self.schedule_control_connection(BackoffBehavior::Wait);
        }

        match self.control_channel.connection() {
            Some(peer) => Ok(peer.clone()),
            None => Err(Error::RemoteNotFound),
        }
    }

    fn set_control_connection(&mut self, peer: AvcPeer) {
        let current_time = fasync::MonotonicInstant::now();
        debug!("Set control connection for {} at: {}", self.peer_id, current_time.into_nanos());

        // If the current connection establishment is within a threshold amount of time from the
        // most recent connection establishment, both connections should be dropped, and should
        // wait a random amount of time before re-establishment.
        if let Some(previous_time) = self.last_control_connected_time.take() {
            let diff = (current_time - previous_time).into_nanos().abs();
            if diff < CONNECTION_THRESHOLD.into_nanos() {
                debug!(
                    "Collision in control connection establishment for {}. Time diff: {}",
                    self.peer_id, diff
                );
                self.inspect.metrics().control_collision();
                self.reset_connections(true);
                return;
            }
        }

        if self.browse_connected() {
            // Browse channel was already established.
            // This indicates that this is a new control channel connection.
            // Reset pre-existing channels before setting a new control channel.
            self.reset_connections(false);
        } else if self.control_connected() {
            // Just reset existing control connection.
            self.reset_control_connection(false);
        }

        info!("{} connected new control channel", self.peer_id);
        self.control_connect_backoff.reset();
        self.attempt_control_connection = false;
        self.last_control_connected_time = Some(current_time);
        self.control_channel.connected(Arc::new(peer));
        self.handle_new_connection_event(AVCTPConnectionType::Control, true);

        self.inspect.record_connected(current_time);
        self.wake_state_watcher();
    }

    fn schedule_browse_connection(&mut self, backoff_behavior: BackoffBehavior) {
        if !self.control_connected() {
            self.schedule_control_connection(backoff_behavior);
        }
        if (self.control_connected()
            || self.control_channel.is_connecting()
            || self.attempt_control_connection)
            && !self.browse_channel.is_connecting()
        {
            self.attempt_browse_connection = true;
            self.wake_state_watcher();
        }
    }

    fn browse_connection(&mut self) -> Result<Arc<AvctpPeer>, Error> {
        match self.browse_channel.connection() {
            Some(peer) => Ok(peer.clone()),
            None => {
                // If we are not connected, schedule a browse connection attempt so a subsequent
                // command can succeed once established.
                self.schedule_browse_connection(BackoffBehavior::Wait);
                Err(Error::RemoteNotFound)
            }
        }
    }

    fn set_browse_connection(&mut self, channel: Channel) {
        let current_time = fasync::MonotonicInstant::now();
        debug!("Set browse connection for {} at: {}", self.peer_id, current_time.into_nanos());

        if channel.max_tx_size() < MIN_BROWSE_TX_SDU_SIZE {
            warn!(
                peer_id:% = self.peer_id,
                max_tx_size = channel.max_tx_size();
                "Browse channel max TX SDU size is below minimum {MIN_BROWSE_TX_SDU_SIZE}, disconnecting"
            );
            self.inspect.metrics().connection_error();
            return;
        }

        // Browse connection may only be established after the control channel (AVRCP 1.6.2
        // Section 4.1.1). Drop it without disturbing any in-flight control connection or scheduling
        // unsolicited outgoing connections.
        if !self.control_connected() {
            warn!(
                peer_id:% = self.peer_id;
                "Browse channel received before control connection, disconnecting"
            );
            self.inspect.metrics().connection_error();
            return;
        }

        // If the current connection establishment is within a threshold amount of time from the
        // most recent connection establishment, both connections should be dropped, and should
        // wait a random amount of time before re-establishment.
        if let Some(previous_time) = self.last_browse_connected_time.take() {
            let diff = (current_time - previous_time).into_nanos().abs();
            if diff < CONNECTION_THRESHOLD.into_nanos() {
                debug!(
                    "Collision in browse connection establishment for {}. Time diff: {}",
                    self.peer_id, diff
                );
                self.inspect.metrics().browse_collision();
                self.reset_browse_connection(true);
                return;
            }
        }

        if self.browse_connected() {
            // Just reset existing browse connection.
            self.reset_browse_connection(false);
        }

        info!("{} connected new browse channel", self.peer_id);
        let peer = AvctpPeer::new(channel);
        self.attempt_browse_connection = false;
        self.last_browse_connected_time = Some(current_time);
        self.browse_channel.connected(Arc::new(peer));
        self.handle_new_connection_event(AVCTPConnectionType::Browse, true);

        self.inspect.metrics().browse_connection();
        self.wake_state_watcher();
    }

    fn set_target_descriptor(&mut self, service: AvrcpService) {
        debug!("Set target descriptor for {}", self.peer_id);
        let supports_browsing = service.supports_browsing();
        self.target_descriptor = Some(service);
        // Record inspect target features.
        self.inspect.record_target_features(service);
        // Clear stale backoff behavior for a rediscovered peer.
        self.control_connect_backoff.reset();
        if !supports_browsing && !self.browse_connected() {
            self.handle_new_connection_event(AVCTPConnectionType::Browse, false);
        }
        self.wake_state_watcher();
    }

    fn set_controller_descriptor(&mut self, service: AvrcpService) {
        debug!("Set controller descriptor for {}", self.peer_id);
        self.controller_descriptor = Some(service);
        self.control_command_handler.set_controller_descriptor(service);
        // Record inspect controller features.
        self.inspect.record_controller_features(service);
        // Clear stale backoff behavior for a rediscovered peer.
        self.control_connect_backoff.reset();
        self.wake_state_watcher();
    }

    fn supports_target_browsing(&self) -> bool {
        self.target_descriptor.is_some_and(|desc| desc.supports_browsing())
    }

    fn supports_controller_browsing(&self) -> bool {
        self.controller_descriptor.is_some_and(|desc| desc.supports_browsing())
    }

    fn set_metrics_node(&mut self, node: MetricsNode) {
        self.inspect.set_metrics_node(node);
    }

    fn wake_state_watcher(&self) {
        debug!("Waking state watcher for {}", self.peer_id);
        self.state_change_listener.state_changed();
    }

    fn update_available_players(&mut self, players: &[MediaPlayerItem]) {
        self.available_players.clear();
        debug!(peer_id:% = self.peer_id; "Available players updated: {players:?}");
        players.iter().for_each(|p| {
            let _ = self.available_players.insert(p.player_id(), p.clone());
        });
    }

    /// Finds the player ID of the addressed player or the player ID of one of the available players
    /// with highest browse level. The player ID is only returned if browsing is supported.
    fn get_candidate_browse_player(&self) -> Option<u16> {
        // let mut players: Vec<&MediaPlayerItem> = Vec::new();
        self.notification_cache
            .get(&discriminant(&ControllerEvent::AddressedPlayerChanged(0)))
            .map_or_else(
                || {
                    let mut players: Vec<&MediaPlayerItem> =
                        self.available_players.values().collect();
                    players.sort_unstable_by(|a, b| b.browse_level().cmp(&a.browse_level()));
                    players.first().map(|p| *p)
                },
                |e| match e {
                    ControllerEvent::AddressedPlayerChanged(player_id) => {
                        self.available_players.get(player_id)
                    }
                    _ => panic!("Shouldn't reach here"),
                },
            )
            .and_then(|p| {
                if p.browse_level() > BrowseLevel::NotBrowsable {
                    Some(p.player_id())
                } else {
                    None
                }
            })
    }
}

impl Drop for RemotePeer {
    fn drop(&mut self) {
        // Stop any stream processors that are currently running on this remote peer.
        self.state_change_listener.terminate();
    }
}

async fn send_vendor_dependent_command_internal(
    peer: Arc<RwLock<RemotePeer>>,
    command: &(impl VendorDependentPdu + PacketEncodable + VendorCommand),
) -> Result<Vec<u8>, Error> {
    let packet = command.encode_packet()?;
    let avc_peer = peer.write().control_connection()?;
    let mut buf = vec![];
    let command_type = command.command_type();
    let mut stream = avc_peer.send_vendor_dependent_command(command_type, &packet[..])?;
    peer.write().inspect.record_command_sent(
        LoggedCommand::vendor_dependent(command_type, command.pdu_id()),
        fasync::BootInstant::now(),
    );

    loop {
        let deadline = fasync::MonotonicInstant::after(COMMAND_RESPONSE_TIMEOUT);
        let response = loop {
            let response = stream
                .next()
                .on_timeout(deadline, || Some(Err(AvctpError::Timeout)))
                .await
                .unwrap_or(Err(AvctpError::PeerDisconnected))?;
            trace!("vendor response {:?}", response);
            match (response.response_type(), command_type) {
                (AvcResponseType::Interim, AvcCommandType::Notify) => break response.1,
                (AvcResponseType::Interim, AvcCommandType::Control | AvcCommandType::Status) => {
                    continue;
                }
                (AvcResponseType::NotImplemented, _) => return Err(Error::CommandNotSupported),
                (AvcResponseType::Rejected, _) => return Err(Error::CommandFailed),
                (AvcResponseType::InTransition, _) => return Err(Error::UnexpectedResponse),
                (AvcResponseType::Changed, _) => return Err(Error::UnexpectedResponse),
                (AvcResponseType::Accepted, AvcCommandType::Control) => break response.1,
                (
                    AvcResponseType::ImplementedStable,
                    AvcCommandType::Status
                    | AvcCommandType::SpecificInquiry
                    | AvcCommandType::GeneralInquiry,
                ) => break response.1,
                _ => return Err(Error::UnexpectedResponse),
            }
        };

        match VendorDependentPreamble::decode(&response[..]) {
            Ok(preamble) => {
                if preamble.pdu_id != command.raw_pdu_id() {
                    warn!(
                        "Received mismatched vendor dependent PDU ID: expected {:#x}, got {:#x}",
                        command.raw_pdu_id(),
                        preamble.pdu_id
                    );
                    return Err(Error::UnexpectedResponse);
                }
                buf.extend_from_slice(&response[preamble.encoded_len()..]);
                match preamble.packet_type() {
                    PacketType::Single | PacketType::Stop => {
                        break;
                    }
                    // Still more to decode. Queue up a continuation call.
                    _ => {}
                }
            }
            Err(e) => {
                warn!("Unable to parse vendor dependent preamble: {:?}", e);
                return Err(Error::PacketError(e));
            }
        };

        let command = RequestContinuingResponseCommand::new(&command.pdu_id());
        let packet = command.encode_packet()?;

        // Continuation frames are intentionally omitted from `commands` inspect history.
        stream = avc_peer.send_vendor_dependent_command(command.command_type(), &packet[..])?;
    }
    Ok(buf)
}

async fn send_browse_command_internal(
    peer: Arc<RwLock<RemotePeer>>,
    pdu_id: u8,
    payload: &[u8],
) -> Result<Vec<u8>, Error> {
    let preamble = BrowsePreamble::new(pdu_id, payload.to_vec());
    let avctp_peer = peer.write().browse_connection()?;

    let mut buf = vec![0; preamble.encoded_len()];
    let _ = preamble.encode(&mut buf[..])?;
    let mut stream = avctp_peer.send_command(&buf[..])?;
    peer.write()
        .inspect
        .record_command_sent(LoggedCommand::browse_from_raw(pdu_id), fasync::BootInstant::now());

    // Wait for result.
    let response = stream
        .next()
        .on_timeout(COMMAND_RESPONSE_TIMEOUT, || Some(Err(AvctpError::Timeout)))
        .await
        .unwrap_or(Err(AvctpError::PeerDisconnected))?;
    trace!("AVRCP response {:?}", response);

    match BrowsePreamble::decode(response.body()) {
        Ok(preamble) => {
            if preamble.pdu_id != pdu_id {
                return Err(Error::UnexpectedResponse);
            }
            Ok(preamble.body)
        }
        Err(e) => {
            warn!("Unable to parse browse preamble: {:?}", e);
            Err(Error::PacketError(e))
        }
    }
}

/// Retrieve the events supported by the peer by issuing a GetCapabilities command.
async fn get_supported_events_internal(
    peer: Arc<RwLock<RemotePeer>>,
) -> Result<HashSet<NotificationEventId>, Error> {
    let cmd = GetCapabilitiesCommand::new(GetCapabilitiesCapabilityId::EventsId);
    debug!("Getting supported events: {:?}", cmd);
    let buf = send_vendor_dependent_command_internal(peer.clone(), &cmd).await?;
    let capabilities = GetCapabilitiesResponse::decode(&buf[..])?;
    let GetCapabilitiesResponse::EventIds(raw_event_ids) = capabilities else {
        warn!(
            "Received unexpected GetCapabilities response {:?} for EventsId request",
            capabilities.capability_id()
        );
        return Err(Error::UnexpectedResponse);
    };
    let mut event_ids = HashSet::new();
    for event_id in raw_event_ids {
        let _ = event_ids.insert(NotificationEventId::try_from(event_id)?);
    }
    Ok(event_ids)
}

#[derive(Debug, Clone)]
pub struct RemotePeerHandle {
    peer: Arc<RwLock<RemotePeer>>,
    _state_watcher: Arc<fasync::Task<()>>,
}

impl Inspect for &mut RemotePeerHandle {
    fn iattach(
        self,
        parent: &fuchsia_inspect::Node,
        name: impl AsRef<str>,
    ) -> Result<(), AttachError> {
        self.peer.write().iattach(parent, name.as_ref())
    }
}

impl RemotePeerHandle {
    /// Create a remote peer and spawns the state watcher tasks around it.
    /// Should only be called by peer manager.
    pub fn spawn_peer(
        peer_id: PeerId,
        target_delegate: Arc<TargetDelegate>,
        profile_proxy: bredr::ProfileProxy,
    ) -> RemotePeerHandle {
        let remote_peer =
            Arc::new(RwLock::new(RemotePeer::new(peer_id, target_delegate, profile_proxy)));

        let state_watcher = fasync::Task::spawn(tasks::state_watcher(remote_peer.clone()));

        RemotePeerHandle { peer: remote_peer, _state_watcher: Arc::new(state_watcher) }
    }

    pub fn set_control_connection(&self, peer: AvcPeer) {
        self.peer.write().set_control_connection(peer);
    }

    pub fn set_browse_connection(&self, channel: Channel) {
        self.peer.write().set_browse_connection(channel);
    }

    pub fn set_target_descriptor(&self, service: AvrcpService) {
        self.peer.write().set_target_descriptor(service);
    }

    pub fn set_controller_descriptor(&self, service: AvrcpService) {
        self.peer.write().set_controller_descriptor(service);
    }

    pub fn set_metrics_node(&self, node: MetricsNode) {
        self.peer.write().set_metrics_node(node);
    }

    pub fn is_control_connected(&self) -> bool {
        self.peer.read().control_connected()
    }

    pub fn is_browse_connected(&self) -> bool {
        self.peer.read().browse_connected()
    }

    /// Returns whether the peer's discovered AVRCP Target service descriptor supports browsing,
    /// or `None` if the Target service descriptor has not been discovered yet.
    pub fn target_supports_browsing(&self) -> Option<bool> {
        self.peer.read().target_descriptor.map(|desc| desc.supports_browsing())
    }

    #[cfg(test)]
    pub fn get_browsable_player(&self) -> Option<BrowsablePlayer> {
        self.peer.read().browsable_player.clone()
    }

    pub fn set_browsable_player(&self, player: Option<BrowsablePlayer>) {
        let mut lock = self.peer.write();
        if player.is_some() && !lock.browse_connected() {
            return;
        }
        if player.is_none() && lock.browsable_player.is_none() {
            return;
        }
        let peer_id = lock.peer_id;
        info!(peer_id:%; "Changing browsable player to {:?}", player.as_ref().map(|p| p.player_id));
        lock.browsable_player = player;
    }

    /// Sends a single passthrough keycode over the control channel.
    pub fn send_avc_passthrough<'a>(
        &self,
        payload: &'a [u8; 2],
    ) -> impl Future<Output = Result<(), Error>> + 'a {
        let peer = self.peer.clone();
        let (peer_id, avc_peer_result) = {
            let mut lock = self.peer.write();
            (lock.peer_id, lock.control_connection())
        };
        let logged_command = LoggedCommand::passthrough_from_byte(payload[0]);
        async move {
            let avc_peer = avc_peer_result?;
            let response_fut = avc_peer.start_avc_passthrough_command(payload).map_err(|e| {
                warn!(peer_id:%; "Error sending avc passthrough command: {e:?}");
                Error::AvctpError(e)
            })?;
            peer.write().inspect.record_command_sent(logged_command, fasync::BootInstant::now());
            let response = response_fut.await;
            match response {
                Ok(AvcCommandResponse(AvcResponseType::Accepted, _)) => Ok(()),
                Ok(AvcCommandResponse(AvcResponseType::NotImplemented, _)) => {
                    info!(peer_id:%; "Passthrough command not implemented: {response:?}");
                    Err(Error::CommandNotSupported)
                }
                Ok(AvcCommandResponse(AvcResponseType::Rejected, _)) => {
                    info!(peer_id:%; "Passthrough command rejected: {response:?}");
                    Err(Error::CommandFailed)
                }
                Ok(other) => {
                    warn!(peer_id:%; "Unhandled passthrough response: {other:?}");
                    Err(Error::UnexpectedResponse)
                }
                Err(e) => {
                    warn!(peer_id:%; "Error sending avc passthrough command: {e:?}");
                    Err(Error::AvctpError(e))
                }
            }
        }
    }

    /// Send a generic vendor dependent command and returns the result as a future.
    /// This method encodes the `command` packet, awaits and decodes all responses, will issue
    /// continuation commands for incomplete responses (eg "get_element_attributes" command), and
    /// will return a result of the decoded packet or an error for any non stable response received
    pub fn send_vendor_dependent_command<'a>(
        &self,
        command: &'a (impl PacketEncodable + VendorCommand),
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + 'a {
        send_vendor_dependent_command_internal(self.peer.clone(), command)
    }

    /// Send AVRCP specific browsing commands as a AVCTP message. This method
    /// first encodes the specific AVRCP command message as a browse preamble
    /// message, which then gets encoded as part of a non-fragmented AVCTP
    /// message. Once it receives a AVCTP response message, it will decode it
    /// into a browse preamble and will return its parameters, so that the
    /// upstream can further decode the message into a specific AVRCP response
    /// message.
    pub fn send_browse_command<'a>(
        &'a self,
        pdu_id: u8,
        payload: &'a [u8],
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + 'a {
        send_browse_command_internal(self.peer.clone(), pdu_id, payload)
    }

    /// Retrieve the events supported by the peer by issuing a GetCapabilities command.
    pub fn get_supported_events(
        &self,
    ) -> impl Future<Output = Result<HashSet<NotificationEventId>, Error>> + '_ {
        get_supported_events_internal(self.peer.clone())
    }

    /// Adds a new controller listener to this remote peer and returns a bounded stream seeded with
    /// the current state of all cached notification values.
    pub fn add_control_listener(&self) -> ControllerEventStream {
        let mut peer_guard = self.peer.write();
        peer_guard.controller_listeners.retain(|sender| !sender.is_closed());
        let (sender, stream) =
            controller_event_channel(peer_guard.notification_cache.values().cloned());
        peer_guard.controller_listeners.push(sender);
        stream
    }

    /// Adds new connection listener to this remote peer.
    pub fn add_connection_listener(
        &self,
        sender: mpsc::UnboundedSender<(AVCTPConnectionType, bool)>,
    ) {
        self.peer.write().connection_listeners.push(sender)
    }

    pub(super) fn subscribe_position_change(&self, interval_secs: u32) -> u64 {
        let (id, waker) = self.peer.write().add_position_change_subscription(interval_secs);
        if let Some(waker) = waker {
            waker.wake();
        }
        id
    }

    pub(super) fn update_position_change_subscription(&self, id: u64, interval_secs: u32) {
        let waker = self.peer.write().update_position_change_subscription(id, interval_secs);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(super) fn remove_position_change_subscription(&self, id: u64) {
        self.peer.write().remove_position_change_subscription(id);
    }

    pub(super) fn cached_playback_position(&self) -> Option<u32> {
        self.peer.read().cached_playback_position()
    }

    /// Used by peer manager to get
    pub fn get_controller(&self) -> Controller {
        Controller::new(self.clone())
    }

    /// Requests an outbound control connection for an explicit client session, clearing any stale
    /// reconnect back-off.
    pub fn request_control_connection(&self) {
        self.peer.write().schedule_control_connection(BackoffBehavior::Reset);
    }

    /// Requests an outbound browse connection for an explicit client session, clearing any stale
    /// control reconnect back-off if control is disconnected.
    pub fn request_browse_connection(&self) {
        self.schedule_browse_connection(BackoffBehavior::Reset);
    }

    /// Schedules an outbound browse connection if not already connected, applying `backoff_behavior`
    /// when the control channel is disconnected.
    fn schedule_browse_connection(&self, backoff_behavior: BackoffBehavior) {
        let mut lock = self.peer.write();
        if !lock.browse_connected() {
            lock.schedule_browse_connection(backoff_behavior);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::packets::Error as PacketError;
    use assert_matches::assert_matches;
    use async_utils::PollExt;
    use bt_avctp::{AvcCommand, AvcCommandStream, AvcPacketType, AvctpCommand, AvctpCommandStream};
    use bt_channel_test_support::{
        Transport, create_test_channels, create_test_channels_with_max_tx,
    };
    use fuchsia_bluetooth::profile::avrcp::{
        AvrcpControllerFeatures, AvrcpProtocolVersion, AvrcpTargetFeatures,
    };
    use futures::stream::FusedStream;
    use futures::{SinkExt, TryStreamExt};
    use std::pin::pin;
    use std::task::Poll;
    use test_case::test_case;

    use diagnostics_assertions::assert_data_tree;
    use fidl_fuchsia_bluetooth::ErrorCode;
    use fidl_fuchsia_bluetooth_avrcp::AvcPanelCommand;
    use fidl_fuchsia_bluetooth_bredr::{ConnectParameters, L2capParameters};
    use fuchsia_async::{self as fasync, DurationExt};
    use fuchsia_inspect_derive::WithInspect;
    use test_profile_server::{ConnectChannel, ConnectRequest, TestProfileServer};

    fn setup_remote_peer(id: PeerId) -> (RemotePeerHandle, Arc<TargetDelegate>, TestProfileServer) {
        let (profile_proxy, profile_server) = TestProfileServer::create_endpoints();
        let target_delegate = Arc::new(TargetDelegate::new());
        let peer_handle = RemotePeerHandle::spawn_peer(id, target_delegate.clone(), profile_proxy);

        (peer_handle, target_delegate, profile_server)
    }

    #[track_caller]
    fn expect_connect_request(
        exec: &mut fasync::TestExecutor,
        profile_server: &mut TestProfileServer,
    ) -> ConnectRequest {
        let mut connect_fut = pin!(profile_server.expect_connect_request());
        match exec.run_until_stalled(&mut connect_fut) {
            Poll::Ready(request) => request,
            Poll::Pending => panic!("Expected connect request to be ready, but was pending"),
        }
    }

    #[track_caller]
    fn accept_connect_with_max_tx(
        request: ConnectRequest,
        transport: Transport,
        max_tx_size: usize,
    ) -> Channel {
        let (local, remote) = create_test_channels_with_max_tx(transport, max_tx_size);
        let channel = local.try_into().expect("channel into FIDL BREDR channel");
        request.responder.send(Ok(channel)).expect("FIDL response should work");
        remote
    }

    #[track_caller]
    fn expect_no_connect(exec: &mut fasync::TestExecutor, profile_server: &mut TestProfileServer) {
        let mut next_request_fut = pin!(profile_server.next());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());
    }

    #[track_caller]
    fn assert_write_initiated(res: Poll<Result<(), zx::Status>>) {
        match res {
            Poll::Ready(Err(e)) => panic!("Write failed: {:?}", e),
            _ => {}
        }
    }

    #[track_caller]
    fn expect_channel_writable(exec: &mut fasync::TestExecutor, channel: &mut Channel) {
        // Should be able to send data over the channel.
        let mut write_fut = channel.send(vec![0; 1]);
        assert_write_initiated(exec.run_until_stalled(&mut write_fut));
    }

    #[track_caller]
    fn expect_channel_closed(exec: &mut fasync::TestExecutor, channel: &mut Channel) {
        let mut write_fut = channel.send(vec![0; 1]);
        let result = exec.run_until_stalled(&mut write_fut).expect("should be ready");
        assert!(result.is_err());
    }

    // Helper function to set incoming control connection.
    fn set_incoming_control_connection(
        peer_handle: &RemotePeerHandle,
        transport: Transport,
    ) -> Channel {
        let (local, remote) = create_test_channels(transport);
        let control_channel = AvcPeer::new(local);
        peer_handle.set_control_connection(control_channel);

        remote
    }

    // Helper function to set incoming browse connection with a specific max TX size.
    fn set_incoming_browse_connection_with_max_tx(
        peer_handle: &RemotePeerHandle,
        transport: Transport,
        max_tx_size: usize,
    ) -> Channel {
        let (local, remote) = create_test_channels_with_max_tx(transport, max_tx_size);
        peer_handle.set_browse_connection(local);

        remote
    }

    // Helper function to set incoming browse connection.
    fn set_incoming_browse_connection(
        peer_handle: &RemotePeerHandle,
        transport: Transport,
    ) -> Channel {
        set_incoming_browse_connection_with_max_tx(peer_handle, transport, Channel::DEFAULT_MAX_TX)
    }

    // Check that the remote will attempt to connect to a peer if we have a profile.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn trigger_connection_test(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer - while unusual, this peer
        // advertises a non-standard PSM.
        let peer_psm = Psm::new(37); // OTS PSM
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: peer_psm,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        assert!(!peer_handle.is_control_connected());

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for control.
        let _remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(peer_psm.into()))
            .accept_with_transport(transport);

        // run until stalled, the connection should be put in place.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // Since peer does not support browsing, verify that outgoing
        // browsing connection was not initiated.
        expect_no_connect(&mut exec, &mut profile_server);
        assert!(!peer_handle.is_browse_connected());
    }

    // Check that the remote will attempt to connect to a peer for both control
    // and browsing.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn trigger_connections_test(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer - while unusual, this peer
        // advertises a non-standard PSM.
        let peer_psm = Psm::new(23); // AVCTP PSM
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: peer_psm,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        assert!(!peer_handle.is_control_connected());

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for control.
        let _remote =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // run until stalled, the connection should be put in place.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Advance time by the maximum amount of time it would take to establish
        // a connection. Browse should NOT be requested after requesting control alone.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
        assert!(!peer_handle.is_browse_connected());

        // Explicitly requesting the browse connection should initiate it.
        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for browse.
        let req = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(u16::from(Psm::new(27)))); // AVCTP_BROWSE
        // The connect request should use ERTM for the browse channel.
        match &req.connection {
            ConnectParameters::L2cap(L2capParameters { parameters: Some(params), .. }) => {
                assert_eq!(
                    params.channel_mode.expect("channel mode should not be None"),
                    fidl_bt::ChannelMode::EnhancedRetransmission
                );
            }
            x => panic!("Expected L2CAP parameters but got: {:?}", x),
        };
        let _remote2 = req.accept_with_transport(transport);

        // run until stalled, the connection should be put in place.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    /// Tests initial connection establishment to a peer.
    /// Tests peer reconnection correctly terminates the old processing task, including the
    /// underlying channel, and spawns a new task to handle incoming requests.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_peer_reconnection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(123);
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer.
        let peer_psm = Psm::new(bredr::PSM_AVCTP);
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: peer_psm,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        assert!(!peer_handle.is_control_connected());

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // Peer should have requested a connection.
        let mut remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(peer_psm.into()))
            .accept_with_transport(transport);

        // Peer should be connected.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Should be able to send data over the channel.
        expect_channel_writable(&mut exec, &mut remote);

        // Advance time by some arbitrary amount before peer decides to reconnect.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(5).after_now());
        let _ = exec.wake_expired_timers();

        // Peer reconnects with a new l2cap connection. Keep the old one alive to validate that it's
        // closed.
        let mut remote2 = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Shouldn't be able to send data over the old channel.
        expect_channel_closed(&mut exec, &mut remote);

        // Should be able to send data over the new channel.
        expect_channel_writable(&mut exec, &mut remote2);
    }

    /// Tests that when inbound and outbound control connections are
    /// established at the same time, AVRCP drops both, and attempts to
    /// reconnect.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_simultaneous_control_connections(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(123);
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        assert!(!peer_handle.is_control_connected());

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We expect to initiate an outbound connection through the profile server.
        let mut remote =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // The inbound connection is accepted (since there were no previous connections).
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Should be able to send data over the channel.
        expect_channel_writable(&mut exec, &mut remote);

        // Advance time by LESS than the CONNECTION_THRESHOLD amount.
        let advance_time = CONNECTION_THRESHOLD.into_nanos() - 100;
        exec.set_fake_time(zx::MonotonicDuration::from_nanos(advance_time).after_now());
        let _ = exec.wake_expired_timers();

        // Simulate inbound connection.
        let mut remote2 = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        // Both the inbound and outbound-initiated control channels should be
        // dropped. Sending data should not work.
        expect_channel_closed(&mut exec, &mut remote);
        expect_channel_closed(&mut exec, &mut remote2);

        // We expect to attempt to reconnect.
        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        let mut _remote3 =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // New channel should be good to go.
        expect_channel_writable(&mut exec, &mut _remote3);
    }

    /// Tests that when connection fails, we don't infinitely retry.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_connection_no_retries(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(123);
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        assert!(!peer_handle.is_control_connected());

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for control.
        expect_connect_request(&mut exec, &mut profile_server)
            .reject(fidl_fuchsia_bluetooth::ErrorCode::Failed);

        // run until stalled, the connection should have failed.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We shouldn't have requested retry.
        expect_no_connect(&mut exec, &mut profile_server);

        // Set control channel manually to test browse channel connection retry
        let _remote = set_incoming_control_connection(&peer_handle, transport);

        // Browse is still not connected, and no outgoing browse connection is started until
        // requested.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);

        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for browse.
        let req = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(u16::from(Psm::new(27)))); // AVCTP_BROWSE
        // Verify that request uses ERTM for browse.
        match &req.connection {
            ConnectParameters::L2cap(L2capParameters { parameters: Some(params), .. }) => {
                assert_eq!(
                    params.channel_mode.expect("channel mode should not be None"),
                    fidl_bt::ChannelMode::EnhancedRetransmission
                );
            }
            x => panic!("Expected L2CAP parameters but got: {:?}", x),
        }
        req.reject(fidl_fuchsia_bluetooth::ErrorCode::Failed);

        // run until stalled, the connection should have failed.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_browse_connected());

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        expect_no_connect(&mut exec, &mut profile_server);
    }

    /// Tests that when inbound and outbound browse connections are
    /// established at the same time, AVRCP drops both, and attempts to
    /// reconnect.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_simultaneous_browse_connections(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(123);
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        assert!(!peer_handle.is_control_connected());

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for control.
        let _remote =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // Run until stalled, the connection should be put in place.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for browse.
        let mut remote2 =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // Run until stalled, the connection should be put in place.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());

        // Should be able to send data over the channel.
        expect_channel_writable(&mut exec, &mut remote2);

        // Advance time by LESS than the CONNECTION_THRESHOLD amount.
        let advance_time = CONNECTION_THRESHOLD.into_nanos() - 200;
        exec.set_fake_time(zx::MonotonicDuration::from_nanos(advance_time).after_now());
        let _ = exec.wake_expired_timers();

        // Simulate inbound browse connection.
        let mut remote3 = set_incoming_browse_connection(&peer_handle, transport);

        // Browse channel should be disconnected, but control channel should remain connected.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        // Both the inbound and outbound-initiated browse channels should be
        // dropped. Sending data should not work.
        expect_channel_closed(&mut exec, &mut remote2);
        expect_channel_closed(&mut exec, &mut remote3);

        // We expect to attempt to reconnect.
        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        let mut remote4 =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());

        // New channel should be good to go.
        expect_channel_writable(&mut exec, &mut remote4);
    }

    /// Tests that when new inbound control connection comes in, previous
    /// control and browse connections are dropped.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_channel_resets_connections(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer - while unusual, this peer
        // advertises a non-standard PSM.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        assert!(!peer_handle.is_control_connected());

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for control.
        let mut remote =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // run until stalled, the connection should be put in place.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We should have requested a connection for browse.
        let mut remote2 =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);

        // run until stalled, the connection should be put in place.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());

        // Should be able to send data over the channels.
        expect_channel_writable(&mut exec, &mut remote);
        expect_channel_writable(&mut exec, &mut remote2);

        // Advance time by some arbitrary amount before peer decides to reconnect.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(5).after_now());
        let _ = exec.wake_expired_timers();

        // After some time, remote peer sends incoming a new l2cap connection
        // for control channel. Keep the old one alive to validate that it's closed.
        let mut remote3 = set_incoming_control_connection(&peer_handle, transport);

        // Run to update watcher state. Control channel should be connected,
        // but browse channel that was previously set should have closed.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        // Shouldn't be able to send data over the old channels.
        expect_channel_closed(&mut exec, &mut remote);
        expect_channel_closed(&mut exec, &mut remote2);
        expect_channel_writable(&mut exec, &mut remote3);

        // Replacement control connection should not automatically initiate a browse connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
        assert!(!peer_handle.is_browse_connected());
    }

    /// Tests that an incoming browse channel arriving before a control connection is dropped
    /// without scheduling outgoing control or browse connections.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_browse_channel_dropped(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (mut peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        // Set the descriptor to simulate service found for a browsing-capable peer.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        // Peer connects with a new l2cap connection for browse channel.
        // Since control channel was not already connected, verify that
        // browse channel was dropped without scheduling outgoing connections.
        let mut remote = set_incoming_browse_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut remote);

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Disconnected",
                browse: "Disconnected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 0u64,
                browse_connections: 0u64,
            }
        });
    }

    /// Tests that when control/browse channels are established by incoming connections,
    /// we handle the future state changes appropriately such as ensuring that the stream tasks
    /// are not started when they already exist.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_incoming_connections(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(123);
        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(id);
        assert!(!peer_handle.is_control_connected());

        // Simulate inbound control connection.
        let mut remote1 = set_incoming_control_connection(&peer_handle, transport);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        // Should be able to send data over the channel.
        expect_channel_writable(&mut exec, &mut remote1);

        // Simulate inbound browse connection.
        let mut remote2 = set_incoming_browse_connection(&peer_handle, transport);

        // Advance time by the maximum amount of time it would take to establish
        // a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());

        // Should be able to send data over the channel.
        expect_channel_writable(&mut exec, &mut remote2);

        // Set the descriptors to simulate service found for peer. Setting the
        // descriptor should wake up the state watcher. At this point, both control and
        // browse connections were already established.
        peer_handle.set_controller_descriptor(AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1
                | AvrcpControllerFeatures::CATEGORY2
                | AvrcpControllerFeatures::SUPPORTSBROWSING
                | AvrcpControllerFeatures::SUPPORTSCOVERARTGETIMAGEPROPERTIES,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 5),
        });
        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());

        // State watcher task should not have panicked since control/browse command stream would
        // not have been taken for the second time.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Set the descriptors to simulate service found for peer. This should
        // trigger state change.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1
                | AvrcpTargetFeatures::CATEGORY2
                | AvrcpTargetFeatures::PLAYERSETTINGS
                | AvrcpTargetFeatures::GROUPNAVIGATION
                | AvrcpTargetFeatures::SUPPORTSBROWSING
                | AvrcpTargetFeatures::SUPPORTSMULTIPLEMEDIAPLAYERS,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 5),
        });
        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());

        // State watcher task should not have panicked since control/browse command stream would
        // not have been taken for the second time.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
    }

    fn attach_inspect_with_metrics(
        peer: &mut RemotePeerHandle,
    ) -> (fuchsia_inspect::Inspector, MetricsNode) {
        let inspect = fuchsia_inspect::Inspector::default();
        let metrics_node = MetricsNode::default().with_inspect(inspect.root(), "metrics").unwrap();
        peer.iattach(inspect.root(), "peer").unwrap();
        peer.set_metrics_node(metrics_node.clone());
        (inspect, metrics_node)
    }

    #[fuchsia::test]
    fn outgoing_connection_error_updates_inspect() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(30789);
        let (mut peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        // Set the descriptor to simulate service found for peer.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        expect_no_connect(&mut exec, &mut profile_server);

        // Advance time by the maximum amount of time it would take to establish a connection.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // We expect to initiate an outbound connection through the profile server. Simulate error.
        expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);

        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Inspect tree should be updated with the connection error count.
        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {},
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 0u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn successful_inbound_connection_updates_inspect_metrics(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(842);
        let (mut peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        // Set the descriptor to simulate service found for peer.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();
        // Peer initiates connection to us.
        let remote1 = set_incoming_control_connection(&peer_handle, transport);

        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Inspect tree should be updated with the connection.
        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
            },
            metrics: contains {
                connection_errors: 0u64,
                control_connections: 1u64,
                browse_connections: 0u64,
            }
        });

        // Peer initiates a browse connection.
        let _remote2 = set_incoming_browse_connection(&peer_handle, transport);

        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Inspect tree should be updated with the browse connection.
        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
            },
            metrics: contains {
                connection_errors: 0u64,
                control_connections: 1u64,
                browse_connections: 1u64,
            }
        });

        // Peer disconnects.
        drop(remote1);
        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        // Inspect tree should be updated with the disconnection.
        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Disconnected",
            },
            metrics: contains {
                connection_errors: 0u64,
                control_connections: 1u64,
                browse_connections: 1u64,
            }
        });
    }

    #[track_caller]
    pub(crate) fn get_next_avctp_command(
        exec: &mut fasync::TestExecutor,
        command_stream: &mut AvctpCommandStream,
    ) -> AvctpCommand {
        exec.run_until_stalled(&mut command_stream.try_next())
            .expect("should be ready")
            .unwrap()
            .expect("has valid command")
    }

    #[track_caller]
    pub(crate) fn get_next_avc_command(
        exec: &mut fasync::TestExecutor,
        command_stream: &mut AvcCommandStream,
    ) -> AvcCommand {
        exec.run_until_stalled(&mut command_stream.try_next())
            .expect("should be ready")
            .unwrap()
            .expect("has valid command")
    }

    // There are some browse commands that are sent out post peer-setup.
    // Verify that those browse commands were successfully sent out and reply
    // with a mock response.
    #[track_caller]
    pub(crate) fn expect_outgoing_commands(
        exec: &mut fasync::TestExecutor,
        avc_stream: &mut AvcCommandStream,
        avctp_stream: &mut AvctpCommandStream,
    ) {
        // Expect get folder items command with media player scope.
        let command = get_next_avctp_command(exec, avctp_stream);
        let params = decode_avctp_command(&command, PduId::GetFolderItems);
        let cmd =
            GetFolderItemsCommand::decode(&params).expect("should have received valid command");
        assert_matches!(cmd.scope(), Scope::MediaPlayerList);
        let mock_resp = GetFolderItemsResponse::new_success(1, vec![]);
        send_avctp_response(PduId::GetFolderItems, &mock_resp, &command);

        // Expect get capabilities command for setting up notification streams.
        let command = get_next_avc_command(exec, avc_stream);
        let (pdu_id, _) = decode_avc_vendor_command(&command).expect("should have succeeded");
        assert_eq!(pdu_id, PduId::GetCapabilities);
        let packets =
            GetCapabilitiesResponse::new_events(&[]).encode_packet().expect("should not fail");
        let _ = command
            .send_response(AvcResponseType::ImplementedStable, &packets[..])
            .expect("should succeed");
    }

    /// Helper function for decoding AVCTP command. It checks that the PduId of the message is
    /// equal to the expected PduId.
    #[track_caller]
    pub(crate) fn decode_avctp_command(command: &AvctpCommand, expected_pdu_id: PduId) -> Vec<u8> {
        // Decode the provided `command` into a PduId and command parameters.
        match BrowseChannelHandler::decode_command(command) {
            Ok((id, packet)) if id == expected_pdu_id => packet,
            result => panic!("[Browse Channel] Received unexpected result: {:?}", result),
        }
    }

    /// Helper function to reply to the command with an AVCTP response.
    #[track_caller]
    pub(crate) fn send_avctp_response(
        pdu_id: PduId,
        response: &impl Encodable<Error = PacketError>,
        command: &AvctpCommand,
    ) {
        let mut buf = vec![0; response.encoded_len()];
        response.encode(&mut buf[..]).expect("should have succeeded");

        send_avctp_response_raw(pdu_id, buf, command)
    }

    /// Helper function to reply to the command with an AVCTP response buffer.
    #[track_caller]
    pub(crate) fn send_avctp_response_raw(pdu_id: PduId, body: Vec<u8>, command: &AvctpCommand) {
        // Send the response back to the remote peer.
        let response_packet = BrowsePreamble::new(u8::from(&pdu_id), body);
        let mut response_buf = vec![0; response_packet.encoded_len()];
        response_packet.encode(&mut response_buf[..]).expect("Encoding should work");

        let _ = command.send_response(&response_buf[..]).expect("should have succeeded");
    }

    #[fuchsia::test]
    fn test_get_candidate_browse_player() {
        let _exec = fasync::TestExecutor::new();

        // Set up peer for testing with available players information.
        let id = PeerId(1);
        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(id);
        peer_handle.peer.write().update_available_players(&[
            // Browsable, OnlyBrowsableWhenAddressed.
            MediaPlayerItem::new(
                1,
                1,
                1,
                PlaybackStatus::Playing,
                [0x0000000000B701EF, 0],
                "player 1".to_string(),
            ),
            // Not browsable
            MediaPlayerItem::new(
                2,
                1,
                1,
                PlaybackStatus::Playing,
                [0x0000000000B70167, 0],
                "player 2".to_string(),
            ),
            // Browsable.
            MediaPlayerItem::new(
                3,
                1,
                1,
                PlaybackStatus::Playing,
                [0x0000000000B7016F, 0],
                "player 3".to_string(),
            ),
        ]);

        // Without addressed player set, player ID with highest browse support level is returned if it exists.
        assert_eq!(
            peer_handle.peer.read().get_candidate_browse_player().expect("should have returned ID"),
            3
        );

        // With addressed player set, addressed player ID is returned if it supports browsing.
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::AddressedPlayerChanged(1));
        assert_eq!(
            peer_handle.peer.read().get_candidate_browse_player().expect("should have returned ID"),
            1
        );

        // With addressed player set to non-browsing supporting player, none is returned.
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::AddressedPlayerChanged(2));
        assert!(peer_handle.peer.read().get_candidate_browse_player().is_none());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn successful_post_browse_connection_setup(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(842);
        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(id);

        // Set the descriptor to simulate service found for peer.
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        // Peer initiates control connection to us.
        let _remote1 = set_incoming_control_connection(&peer_handle, transport);
        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Peer initiates a browse connection.
        let remote2 = set_incoming_browse_connection(&peer_handle, transport);
        // Run to update watcher state.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        let remote_peer = AvctpPeer::new(remote2);
        let mut remote_command_stream = remote_peer.take_command_stream();

        // Should have sent a request to get all players.
        // Expect get folder items command with media player scope.
        let command = get_next_avctp_command(&mut exec, &mut remote_command_stream);
        let params = decode_avctp_command(&command, PduId::GetFolderItems);
        let cmd =
            GetFolderItemsCommand::decode(&params).expect("should have received valid command");
        assert_matches!(cmd.scope(), Scope::MediaPlayerList);

        const PLAYER_1_ID: u16 = 1003; // player with higher browseability.
        const PLAYER_2_ID: u16 = 1004;
        let mock_players = vec![
            BrowseableItem::MediaPlayer(MediaPlayerItem::new(
                PLAYER_1_ID,
                1,
                1,
                PlaybackStatus::Playing,
                // Browsable.
                [0x0000000000B7016F as u64, 0x02000000000000 as u64],
                "player 1".to_string(),
            )),
            BrowseableItem::MediaPlayer(MediaPlayerItem::new(
                PLAYER_2_ID,
                1,
                1,
                PlaybackStatus::Playing,
                // Browsable, OnlyBrowsableWhenAddressed.
                [0x0000000000B701EF as u64, 0x02000000000000 as u64],
                "player 2".to_string(),
            )),
        ];
        let mock_resp = GetFolderItemsResponse::new_success(1, mock_players);
        send_avctp_response(PduId::GetFolderItems, &mock_resp, &command);

        // Should have sent a request to set browsed player.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let command = get_next_avctp_command(&mut exec, &mut remote_command_stream);
        // Ensure command params are correct.
        let params = decode_avctp_command(&command, PduId::SetBrowsedPlayer);
        let cmd =
            SetBrowsedPlayerCommand::decode(&params).expect("should have received valid command");
        assert_eq!(cmd.player_id(), 1003); // Player with "higher" browsing capability is set as browsed player.
        // Create mock response.
        let resp =
            SetBrowsedPlayerResponse::new_success(0, 0, vec![]).expect("should not return error");
        send_avctp_response(PduId::SetBrowsedPlayer, &resp, &command);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Should have set browsed player.
        let player = peer_handle.get_browsable_player().expect("should have been set");
        assert_eq!(player.player_id, PLAYER_1_ID);
        assert_eq!(player.uid_counter, None);
        assert_eq!(player.num_items, 0);
        assert_eq!(player.sub_folders.len(), 0);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_control_command_loop_exits_gracefully(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(842);
        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(id);

        // Simulate inbound control connection.
        let mut remote_control = set_incoming_control_connection(&peer_handle, transport);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // Simulate inbound browse connection.
        let _remote_browse = set_incoming_browse_connection(&peer_handle, transport);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());

        // Set the descriptors to simulate service found for peer.
        peer_handle.set_controller_descriptor(AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1
                | AvrcpControllerFeatures::CATEGORY2
                | AvrcpControllerFeatures::SUPPORTSBROWSING
                | AvrcpControllerFeatures::SUPPORTSCOVERARTGETIMAGEPROPERTIES,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 5),
        });
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Send erroneous data over the control channel.
        let mut write_fut = remote_control.send(vec![0, 17, 14, 0, 72]);
        exec.run_until_stalled(&mut write_fut)
            .expect("should be ready")
            .expect("write should succeed");

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Should have gracefully disconnected all connections.
        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_browse_command_loop_exits_gracefully(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(842);
        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(id);

        // Simulate inbound control connection.
        let _remote_control = set_incoming_control_connection(&peer_handle, transport);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // Simulate inbound browse connection.
        let (local_browse, mut remote_browse) = match transport {
            Transport::Socket => {
                let (remote, local) = zx::Socket::create_datagram();
                assert!(local.half_close().is_ok());
                (
                    Channel::from_socket_infallible(local, Channel::DEFAULT_MAX_TX),
                    Channel::from_socket_infallible(remote, Channel::DEFAULT_MAX_TX),
                )
            }
            Transport::Fidl => create_test_channels(transport),
        };

        peer_handle.set_browse_connection(local_browse);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());

        // Set the descriptors to simulate service found for peer.
        peer_handle.set_controller_descriptor(AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1
                | AvrcpControllerFeatures::CATEGORY2
                | AvrcpControllerFeatures::SUPPORTSBROWSING
                | AvrcpControllerFeatures::SUPPORTSCOVERARTGETIMAGEPROPERTIES,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 5),
        });
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        match transport {
            Transport::Socket => {
                // Send data over the browse channel with socket that'll cause error on write.
                let mut write_fut = remote_browse.send(vec![1, 1]);
                let _ = exec
                    .run_until_stalled(&mut write_fut)
                    .expect("should be ready")
                    .expect_err("should have failed");
            }
            Transport::Fidl => {
                // For FIDL, we just drop the remote side to trigger EOF.
                drop(remote_browse);
            }
        }

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Should have gracefully disconnected only the browse connection.
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn outgoing_browse_channel_below_min_mtu_rejected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (mut peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // Establish control connection.
        let mut control_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Request outgoing browse connection and advance time so it starts.
        peer_handle.request_browse_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        // Return a browse channel with a max TX SDU size one byte below the minimum.
        let request = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()));
        let mut browse_small_remote =
            accept_connect_with_max_tx(request, transport, MIN_BROWSE_TX_SDU_SIZE - 1);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_writable(&mut exec, &mut control_remote);
        expect_channel_closed(&mut exec, &mut browse_small_remote);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
                browse: "Disconnected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 1u64,
                browse_connections: 0u64,
            }
        });

        // Verify that the failed browse connection does not automatically retry.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);

        // Request browse connection again and verify that exact MIN_BROWSE_TX_SDU_SIZE succeeds.
        peer_handle.request_browse_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        let request = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()));
        let mut browse_ok_remote =
            accept_connect_with_max_tx(request, transport, MIN_BROWSE_TX_SDU_SIZE);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
        expect_channel_writable(&mut exec, &mut browse_ok_remote);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_browse_channel_below_min_mtu_rejected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (mut peer_handle, _target_delegate, _profile_server) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        let mut control_remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Incoming browse connection below MIN_BROWSE_TX_SDU_SIZE should be rejected and dropped.
        let mut browse_small_remote = set_incoming_browse_connection_with_max_tx(
            &peer_handle,
            transport,
            MIN_BROWSE_TX_SDU_SIZE - 1,
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_writable(&mut exec, &mut control_remote);
        expect_channel_closed(&mut exec, &mut browse_small_remote);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
                browse: "Disconnected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 1u64,
                browse_connections: 0u64,
            }
        });

        // Incoming browse connection with exact MIN_BROWSE_TX_SDU_SIZE should be accepted.
        let mut browse_ok_remote = set_incoming_browse_connection_with_max_tx(
            &peer_handle,
            transport,
            MIN_BROWSE_TX_SDU_SIZE,
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());
        expect_channel_writable(&mut exec, &mut browse_ok_remote);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_browse_channel_below_min_mtu_keeps_existing_connection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (mut peer_handle, _target_delegate, _profile_server) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        let mut control_remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        let mut browse_ok_remote = set_incoming_browse_connection_with_max_tx(
            &peer_handle,
            transport,
            MIN_BROWSE_TX_SDU_SIZE,
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
        expect_channel_writable(&mut exec, &mut browse_ok_remote);

        // An undersized incoming browse channel arriving within CONNECTION_THRESHOLD must be
        // dropped without triggering collision teardown of the active browse channel.
        let mut browse_small_early = set_incoming_browse_connection_with_max_tx(
            &peer_handle,
            transport,
            MIN_BROWSE_TX_SDU_SIZE - 1,
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut browse_small_early);
        expect_channel_writable(&mut exec, &mut browse_ok_remote);

        // An undersized incoming browse channel arriving after CONNECTION_THRESHOLD must also
        // drop only the new channel while keeping the active browse channel connected.
        exec.set_fake_time((CONNECTION_THRESHOLD * 2).after_now());
        let _ = exec.wake_expired_timers();

        let mut browse_small_late = set_incoming_browse_connection_with_max_tx(
            &peer_handle,
            transport,
            MIN_BROWSE_TX_SDU_SIZE - 1,
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut browse_small_late);
        expect_channel_writable(&mut exec, &mut browse_ok_remote);
        expect_channel_writable(&mut exec, &mut control_remote);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
                browse: "Connected",
            },
            metrics: contains {
                connection_errors: 2u64,
                browse_channel_collisions: 0u64,
                control_connections: 1u64,
                browse_connections: 1u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_browse_channel_below_min_mtu_preserves_in_flight_outgoing_connect(
        transport: Transport,
    ) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (mut peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        let _control_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Start outgoing browse connection and hold its request in flight.
        peer_handle.request_browse_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let browse_request = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()));

        // While the outgoing browse connect is in flight, an undersized incoming browse channel
        // arrives and is dropped without resetting the Connecting state.
        let mut browse_small_remote = set_incoming_browse_connection_with_max_tx(
            &peer_handle,
            transport,
            MIN_BROWSE_TX_SDU_SIZE - 1,
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut browse_small_remote);

        // Completing the in-flight outgoing browse connect with a valid channel succeeds.
        let mut browse_ok_remote =
            accept_connect_with_max_tx(browse_request, transport, MIN_BROWSE_TX_SDU_SIZE);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
        expect_channel_writable(&mut exec, &mut browse_ok_remote);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
                browse: "Connected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 1u64,
                browse_connections: 1u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn outgoing_browse_channel_below_min_mtu_keeps_existing_incoming_connection(
        transport: Transport,
    ) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let id = PeerId(1);
        let (mut peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();

        let mut control_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Start outgoing browse connection and hold its request in flight.
        peer_handle.request_browse_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let browse_request = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()));

        // Peer completes a valid incoming browse connection while our outgoing attempt is pending.
        let mut browse_ok_remote = set_incoming_browse_connection_with_max_tx(
            &peer_handle,
            transport,
            MIN_BROWSE_TX_SDU_SIZE,
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
        expect_channel_writable(&mut exec, &mut browse_ok_remote);

        // Outgoing attempt resolves late with an undersized channel; only the undersized outgoing
        // channel should be dropped while the valid incoming browse connection stays connected.
        let mut browse_small_remote =
            accept_connect_with_max_tx(browse_request, transport, MIN_BROWSE_TX_SDU_SIZE - 1);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut browse_small_remote);
        expect_channel_writable(&mut exec, &mut browse_ok_remote);
        expect_channel_writable(&mut exec, &mut control_remote);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
                browse: "Connected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 1u64,
                browse_connections: 1u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_connection_during_delay_skips_outgoing_connect(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let id = PeerId(42);
        let (mut peer_handle, _target_delegate, mut profile_requests) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        let mut next_request_fut = pin!(profile_requests.next());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());

        // Incoming connection arrives while the outgoing connection task is sleeping.
        let mut remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Expire the outgoing connection delay; no outgoing connect request should be made.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());
        assert!(peer_handle.is_control_connected());
        expect_channel_writable(&mut exec, &mut remote);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
            },
            metrics: contains {
                connection_errors: 0u64,
                control_connections: 1u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn outgoing_protocol_error_preserves_incoming_connection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let id = PeerId(43);
        let (mut peer_handle, _target_delegate, mut profile_requests) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        let mut next_request_fut = pin!(profile_requests.next());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());

        // Expire the delay so the outgoing Profile.Connect request is in flight.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let responder = match exec.run_until_stalled(&mut next_request_fut) {
            Poll::Ready(Some(Ok(bredr::ProfileRequest::Connect { responder, .. }))) => responder,
            x => panic!("Expected ready profile connection, got: {x:?}"),
        };

        // Incoming connection arrives before the outgoing attempt resolves.
        let mut remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Outgoing attempt fails with a protocol error; the incoming connection should stay up.
        responder.send(Err(ErrorCode::Failed)).expect("FIDL response should be ok");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        expect_channel_writable(&mut exec, &mut remote);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 1u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn outgoing_channel_conversion_error_resets_incoming_connection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let id = PeerId(44);
        let (mut peer_handle, _target_delegate, mut profile_requests) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        let mut next_request_fut = pin!(profile_requests.next());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());

        // Expire the delay so the outgoing Profile.Connect request is in flight.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let responder = match exec.run_until_stalled(&mut next_request_fut) {
            Poll::Ready(Some(Ok(bredr::ProfileRequest::Connect { responder, .. }))) => responder,
            x => panic!("Expected ready profile connection, got: {x:?}"),
        };

        // Incoming connection arrives before the outgoing attempt resolves.
        let _remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Returning an invalid bredr::Channel fails TryInto (ConnectError::Fatal) and resets
        // connections unconditionally without scheduling reconnection.
        responder.send(Ok(bredr::Channel::default())).expect("FIDL response should be ok");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let mut next_request_fut = pin!(profile_requests.next());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Disconnected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 1u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn outgoing_fidl_error_resets_incoming_connection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let id = PeerId(45);
        let (mut peer_handle, _target_delegate, mut profile_requests) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();

        let mut next_request_fut = pin!(profile_requests.next());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());

        // Expire the delay so the outgoing Profile.Connect request is in flight.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let responder = match exec.run_until_stalled(&mut next_request_fut) {
            Poll::Ready(Some(Ok(bredr::ProfileRequest::Connect { responder, .. }))) => responder,
            x => panic!("Expected ready profile connection, got: {x:?}"),
        };

        // Incoming connection arrives before the outgoing attempt resolves.
        let _remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Closing the Profile server causes a FIDL transport error (ConnectError::Fatal),
        // which resets connections unconditionally.
        drop(responder);
        drop(next_request_fut);
        drop(profile_requests);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Disconnected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 1u64,
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn control_disconnect_during_browse_delay_skips_outgoing_browse_connect(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let id = PeerId(46);
        let (mut peer_handle, _target_delegate, mut profile_requests) = setup_remote_peer(id);
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        // Establish an incoming control connection and request browse so state_watcher spawns the
        // delayed outgoing browse connection task.
        let remote_control = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        peer_handle.request_browse_connection();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        let mut next_request_fut = pin!(profile_requests.next());
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());

        // Control disconnects while the browse connection task is still sleeping.
        drop(remote_control);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        // Expire the browse connection delay; no outgoing browse connect request should be made.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        assert!(exec.run_until_stalled(&mut next_request_fut).is_pending());
        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Disconnected",
                browse: "Disconnected",
            },
            metrics: contains {
                connection_errors: 0u64,
                control_connections: 1u64,
            }
        });
    }

    /// Verifies that a CompanyId response (empty or non-empty) to a `GetCapabilities(EventsId)`
    /// request is rejected as `Error::UnexpectedResponse` without panicking.
    #[test_case(GetCapabilitiesResponse::new_btsig_company() ; "non_empty_company_id")]
    #[test_case(GetCapabilitiesResponse::CompanyIds(vec![]) ; "empty_company_id")]
    #[fuchsia::test]
    fn company_id_response_to_get_supported_events_is_handled(response: GetCapabilitiesResponse) {
        let mut exec = fasync::TestExecutor::new();

        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(PeerId(842));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let remote = set_incoming_control_connection(&peer_handle, Transport::Fidl);
        let remote_avc_peer = AvcPeer::new(remote);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();

        // The notifications task sends GetCapabilities(EventsId) automatically when the control
        // channel connects to a peer with a Target record.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        let (pdu_id, params) = decode_avc_vendor_command(&command).expect("should have succeeded");
        assert_eq!(pdu_id, PduId::GetCapabilities);
        let cmd = GetCapabilitiesCommand::decode(params).expect("valid command");
        assert_eq!(cmd.capability_id(), GetCapabilitiesCapabilityId::EventsId);

        let packet = response.encode_packet().expect("should not fail");
        let _ = command
            .send_response(AvcResponseType::ImplementedStable, &packet[..])
            .expect("should succeed");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // A direct request for supported events returns UnexpectedResponse.
        let mut events_fut = pin!(peer_handle.get_supported_events());
        exec.run_until_stalled(&mut events_fut).expect_pending("should not be ready");
        let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        let _ = command
            .send_response(AvcResponseType::ImplementedStable, &packet[..])
            .expect("should succeed");
        let result = exec.run_until_stalled(&mut events_fut).expect("should be ready");
        assert_matches!(result, Err(Error::UnexpectedResponse));
    }

    #[fuchsia::test]
    fn outgoing_commands_recorded_in_inspect() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (mut peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(42));
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        // When disconnected, commands fail and must not be recorded in `commands`.
        let passthrough_play = [AvcPanelCommand::Play.into_primitive(), 0x00];
        assert_matches!(
            exec.run_until_stalled(&mut pin!(peer_handle.send_avc_passthrough(&passthrough_play))),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        let vol_cmd = SetAbsoluteVolumeCommand::new(10).expect("valid volume");
        assert_matches!(
            exec.run_until_stalled(&mut pin!(peer_handle.send_vendor_dependent_command(&vol_cmd))),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_browse_command(u8::from(&PduId::GetFolderItems), &[])
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                commands: {},
            },
            metrics: contains {},
        });

        // Connect control and browse channels (without a target descriptor so auto-setup tasks
        // don't inject extra commands).
        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_browse = set_incoming_browse_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let remote_avctp = AvctpPeer::new(remote_browse);
        let mut avc_stream = remote_avc.take_command_stream();
        let mut avctp_stream = remote_avctp.take_command_stream();

        // 1. Passthrough press (recorded immediately upon transmission, even before peer reply).
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(2_000_000_000));
        let mut play_press_fut = pin!(peer_handle.send_avc_passthrough(&passthrough_play));
        exec.run_until_stalled(&mut play_press_fut).expect_pending("awaiting response");
        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                commands: {
                    "0": {
                        "@time": 2_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: true,
                    },
                },
            },
            metrics: contains {},
        });
        let cmd = get_next_avc_command(&mut exec, &mut avc_stream);
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(2_500_000_000));
        cmd.send_response(AvcResponseType::Accepted, &passthrough_play).expect("send reply");
        drop(cmd);
        assert_matches!(exec.run_until_stalled(&mut play_press_fut), Poll::Ready(Ok(())));

        // 2. Passthrough release (rejected by peer; still recorded since it was sent).
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(3_000_000_000));
        let passthrough_play_release = [AvcPanelCommand::Play.into_primitive() | 0x80, 0x00];
        let mut play_release_fut =
            pin!(peer_handle.send_avc_passthrough(&passthrough_play_release));
        exec.run_until_stalled(&mut play_release_fut).expect_pending("awaiting response");
        let cmd = get_next_avc_command(&mut exec, &mut avc_stream);
        cmd.send_response(AvcResponseType::Rejected, &passthrough_play_release)
            .expect("send reply");
        drop(cmd);
        assert_matches!(
            exec.run_until_stalled(&mut play_release_fut),
            Poll::Ready(Err(Error::CommandFailed))
        );

        // 3. Unknown passthrough key that times out; still recorded at send time.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(4_000_000_000));
        let unknown_passthrough = [0x10, 0x00];
        let mut unknown_fut = pin!(peer_handle.send_avc_passthrough(&unknown_passthrough));
        exec.run_until_stalled(&mut unknown_fut).expect_pending("awaiting response");
        drop(get_next_avc_command(&mut exec, &mut avc_stream));
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(6_000_000_000));
        let _ = exec.wake_expired_timers();
        assert_matches!(
            exec.run_until_stalled(&mut unknown_fut),
            Poll::Ready(Err(Error::AvctpError(AvctpError::Timeout)))
        );

        // 4. Vendor-dependent Control command (`SetAbsoluteVolume`), recorded before response.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(7_000_000_000));
        let mut vol_fut = pin!(peer_handle.send_vendor_dependent_command(&vol_cmd));
        exec.run_until_stalled(&mut vol_fut).expect_pending("awaiting response");
        drop(get_next_avc_command(&mut exec, &mut avc_stream));

        // 5. Fragmented vendor-dependent Status command (`GetElementAttributes`): peer responds with
        // Start then Stop so `bt-avrcp` issues an internal `RequestContinuingResponse`. Only the
        // initial `GetElementAttributes` command should be recorded.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(8_000_000_000));
        let attr_cmd = GetElementAttributesCommand::all_attributes();
        let mut attr_fut = pin!(peer_handle.send_vendor_dependent_command(&attr_cmd));
        exec.run_until_stalled(&mut attr_fut).expect_pending("awaiting Start response");
        let first_req = get_next_avc_command(&mut exec, &mut avc_stream);
        let start_preamble = VendorDependentPreamble::new(
            u8::from(&PduId::GetElementAttributes),
            PacketType::Start,
            1,
        );
        let mut start_resp = vec![0u8; start_preamble.encoded_len()];
        start_preamble.encode(&mut start_resp[..]).expect("encode start preamble");
        start_resp.push(0x00);
        first_req
            .send_response(AvcResponseType::ImplementedStable, &start_resp)
            .expect("send start");
        drop(first_req);
        exec.run_until_stalled(&mut attr_fut).expect_pending("awaiting Stop response");
        let cont_req = get_next_avc_command(&mut exec, &mut avc_stream);
        let (cont_pdu, _) = decode_avc_vendor_command(&cont_req).expect("decode continuation");
        assert_eq!(cont_pdu, PduId::RequestContinuingResponse);
        let stop_preamble = VendorDependentPreamble::new(
            u8::from(&PduId::GetElementAttributes),
            PacketType::Stop,
            0,
        );
        let mut stop_resp = vec![0u8; stop_preamble.encoded_len()];
        stop_preamble.encode(&mut stop_resp[..]).expect("encode stop preamble");
        cont_req.send_response(AvcResponseType::ImplementedStable, &stop_resp).expect("send stop");
        drop(cont_req);
        assert_matches!(exec.run_until_stalled(&mut attr_fut), Poll::Ready(Ok(_)));

        // 6. `GetPlayStatus` is filtered out to avoid polling spam from `bt-a2dp`.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(9_000_000_000));
        let play_status_cmd = GetPlayStatusCommand::new();
        let mut play_status_fut = pin!(peer_handle.send_vendor_dependent_command(&play_status_cmd));
        exec.run_until_stalled(&mut play_status_fut).expect_pending("awaiting response");
        drop(get_next_avc_command(&mut exec, &mut avc_stream));

        // 7. Browse channel commands (known and unknown PDU IDs).
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(10_000_000_000));
        let mut browse_fut = pin!(
            peer_handle.send_browse_command(u8::from(&PduId::SetBrowsedPlayer), &[0x00, 0x01],)
        );
        exec.run_until_stalled(&mut browse_fut).expect_pending("awaiting response");
        drop(get_next_avctp_command(&mut exec, &mut avctp_stream));

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(11_000_000_000));
        let mut unknown_browse_fut = pin!(peer_handle.send_browse_command(0xee, &[]));
        exec.run_until_stalled(&mut unknown_browse_fut).expect_pending("awaiting response");
        drop(get_next_avctp_command(&mut exec, &mut avctp_stream));

        // Drop pending response streams and remote sockets so subsequent writes fail immediately
        // with `PeerWrite(PEER_CLOSED)`. Failed writes must not be recorded.
        drop(vol_fut);
        drop(play_status_fut);
        drop(browse_fut);
        drop(unknown_browse_fut);
        drop(avc_stream);
        drop(remote_avc);
        drop(avctp_stream);
        drop(remote_avctp);
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(12_000_000_000));
        assert_matches!(
            exec.run_until_stalled(&mut pin!(peer_handle.send_avc_passthrough(&passthrough_play))),
            Poll::Ready(Err(Error::AvctpError(AvctpError::PeerWrite(zx::Status::PEER_CLOSED))))
        );
        assert_matches!(
            exec.run_until_stalled(&mut pin!(peer_handle.send_vendor_dependent_command(&vol_cmd))),
            Poll::Ready(Err(Error::AvctpError(_)))
        );
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_browse_command(u8::from(&PduId::ChangePath), &[])
            )),
            Poll::Ready(Err(Error::AvctpError(_)))
        );

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                commands: {
                    "0": {
                        "@time": 2_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: true,
                    },
                    "1": {
                        "@time": 3_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: false,
                    },
                    "2": {
                        "@time": 4_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Unknown(0x10)",
                        pressed: true,
                    },
                    "3": {
                        "@time": 7_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Control",
                        command: "SetAbsoluteVolume",
                    },
                    "4": {
                        "@time": 8_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Status",
                        command: "GetElementAttributes",
                    },
                    "5": {
                        "@time": 10_000_000_000i64,
                        direction: "sent",
                        channel: "browse",
                        command: "SetBrowsedPlayer",
                    },
                    "6": {
                        "@time": 11_000_000_000i64,
                        direction: "sent",
                        channel: "browse",
                        command: "Unknown(0xee)",
                    },
                },
            },
            metrics: contains {},
        });
    }

    #[fuchsia::test]
    fn passthrough_recorded_if_dropped_and_skipped_on_tx_label_exhaustion() {
        const MAX_IN_FLIGHT_TX_LABELS: usize = 16;

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (mut peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(43));
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_stream = remote_avc.take_command_stream();

        // A passthrough command whose future is dropped before a response arrives was already
        // transmitted and must still remain recorded in inspect.
        let play_payload = [AvcPanelCommand::Play.into_primitive(), 0x00];
        {
            let mut play_fut = pin!(peer_handle.send_avc_passthrough(&play_payload));
            exec.run_until_stalled(&mut play_fut).expect_pending("awaiting response");
        }
        drop(get_next_avc_command(&mut exec, &mut avc_stream));

        // Exhaust all 16 AVCTP transaction labels with pending `GetPlayStatus` commands (filtered
        // from inspect so `commands` retains only the dropped `Play` entry).
        let play_status_cmd = GetPlayStatusCommand::new();
        let mut pending = Vec::with_capacity(MAX_IN_FLIGHT_TX_LABELS);
        for _ in 0..MAX_IN_FLIGHT_TX_LABELS {
            let mut fut = Box::pin(peer_handle.send_vendor_dependent_command(&play_status_cmd));
            exec.run_until_stalled(&mut fut).expect_pending("holding tx label");
            pending.push(fut);
        }

        // Next passthrough command fails immediately with TX label exhaustion
        // (`OutOfTransactionLabels`) and must NOT be recorded in `commands`.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(2_000_000_000));
        let pause_payload = [AvcPanelCommand::Pause.into_primitive(), 0x00];
        assert_matches!(
            exec.run_until_stalled(&mut pin!(peer_handle.send_avc_passthrough(&pause_payload))),
            Poll::Ready(Err(Error::AvctpError(AvctpError::OutOfTransactionLabels)))
        );

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                commands: {
                    "0": {
                        "@time": 1_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: true,
                    },
                },
            },
            metrics: contains {},
        });
        drop(pending);
    }

    #[fuchsia::test]
    fn notification_stream_registrations_recorded_in_inspect() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (mut peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(77));
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let _pos_sub = peer_handle.get_controller().subscribe_position_change(1);
        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_stream = remote_avc.take_command_stream();

        // Advance `state_watcher` so `pump_notifications` issues `GetCapabilities`.
        let cap_cmd = get_next_avc_command(&mut exec, &mut avc_stream);
        let (pdu_id, _) = decode_avc_vendor_command(&cap_cmd).expect("valid vendor command");
        assert_eq!(pdu_id, PduId::GetCapabilities);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(6_000_000_000));
        let response = GetCapabilitiesResponse::new_events(&[
            u8::from(&NotificationEventId::EventPlaybackStatusChanged),
            u8::from(&NotificationEventId::EventPlaybackPosChanged),
        ])
        .encode_packet()
        .expect("encode capabilities");
        cap_cmd.send_response(AvcResponseType::ImplementedStable, &response[..]).expect("reply");

        // Drain both outgoing RegisterNotification commands from `pump_notifications`.
        let first = get_next_avc_command(&mut exec, &mut avc_stream);
        let second = get_next_avc_command(&mut exec, &mut avc_stream);
        let (first_pdu, _) = decode_avc_vendor_command(&first).expect("valid register cmd");
        let (second_pdu, _) = decode_avc_vendor_command(&second).expect("valid register cmd");
        assert_eq!(first_pdu, PduId::RegisterNotification);
        assert_eq!(second_pdu, PduId::RegisterNotification);

        // `GetCapabilities` and `EventPlaybackStatusChanged` are logged;
        // `EventPlaybackPosChanged` is filtered out.
        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                commands: {
                    "0": {
                        "@time": 5_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Status",
                        command: "GetCapabilities",
                    },
                    "1": {
                        "@time": 6_000_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Notify",
                        command: "RegisterNotification",
                        event_id: "EventPlaybackStatusChanged",
                    },
                },
            },
            metrics: contains {},
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn vendor_dependent_command_interim_does_not_reset_timeout(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(PeerId(843));
        let remote_control = set_incoming_control_connection(&peer_handle, transport);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_cmd_stream = remote_avc.take_command_stream();

        let cmd = GetPlayStatusCommand::new();
        let mut cmd_fut = pin!(peer_handle.send_vendor_dependent_command(&cmd));
        exec.run_until_stalled(&mut cmd_fut).expect_pending("waiting for response");

        let command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);

        // Send an Interim response 1.5s into the 2s deadline.
        exec.set_fake_time(zx::MonotonicDuration::from_millis(1500).after_now());
        let _ = exec.wake_expired_timers();
        let _ = command.send_response(AvcResponseType::Interim, &[]).expect("send interim");
        exec.run_until_stalled(&mut cmd_fut).expect_pending("interim must not finish command");

        // Advancing 600ms (2.1s total) must expire the original deadline despite the Interim frame.
        exec.set_fake_time(zx::MonotonicDuration::from_millis(600).after_now());
        let _ = exec.wake_expired_timers();
        assert_matches!(
            exec.run_until_stalled(&mut cmd_fut).expect("command should time out"),
            Err(Error::AvctpError(AvctpError::Timeout))
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn vendor_dependent_command_continuation_gets_fresh_timeout(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(PeerId(846));
        let remote_control = set_incoming_control_connection(&peer_handle, transport);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_cmd_stream = remote_avc.take_command_stream();

        let cmd = GetElementAttributesCommand::all_attributes();
        let mut cmd_fut = pin!(peer_handle.send_vendor_dependent_command(&cmd));
        exec.run_until_stalled(&mut cmd_fut).expect_pending("waiting for start fragment");

        let first_req = get_next_avc_command(&mut exec, &mut avc_cmd_stream);

        // Reply with a Start fragment 1.5s into the initial 2s deadline.
        exec.set_fake_time(zx::MonotonicDuration::from_millis(1500).after_now());
        let _ = exec.wake_expired_timers();
        let start_preamble = VendorDependentPreamble::new(
            u8::from(&PduId::GetElementAttributes),
            PacketType::Start,
            1,
        );
        let mut start_resp = vec![0u8; start_preamble.encoded_len()];
        start_preamble.encode(&mut start_resp[..]).expect("encode start preamble");
        start_resp.push(0x00);
        first_req
            .send_response(AvcResponseType::ImplementedStable, &start_resp)
            .expect("send start fragment");
        drop(first_req);

        // Receive the RequestContinuingResponse and hold it unanswered.
        exec.run_until_stalled(&mut cmd_fut).expect_pending("waiting for continuation");
        let cont_req = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
        let (cont_pdu, _) = decode_avc_vendor_command(&cont_req).expect("decode continuation");
        assert_eq!(cont_pdu, PduId::RequestContinuingResponse);

        // Advancing 1.0s (2.5s total, past the initial 2s deadline) must stay pending because the
        // continuation request received a fresh 2s deadline.
        exec.set_fake_time(zx::MonotonicDuration::from_millis(1000).after_now());
        let _ = exec.wake_expired_timers();
        exec.run_until_stalled(&mut cmd_fut)
            .expect_pending("continuation should have its own deadline");

        // Advancing another 1.1s (2.1s since continuation request) must time out.
        exec.set_fake_time(zx::MonotonicDuration::from_millis(1100).after_now());
        let _ = exec.wake_expired_timers();
        assert_matches!(
            exec.run_until_stalled(&mut cmd_fut).expect("continuation should time out"),
            Err(Error::AvctpError(AvctpError::Timeout))
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn vendor_dependent_command_rejects_mismatched_pdu_id(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(PeerId(844));
        let remote_control = set_incoming_control_connection(&peer_handle, transport);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_cmd_stream = remote_avc.take_command_stream();

        let status_cmd = GetPlayStatusCommand::new();
        let mut status_fut = pin!(peer_handle.send_vendor_dependent_command(&status_cmd));
        exec.run_until_stalled(&mut status_fut).expect_pending("waiting for play status");
        let status_command = get_next_avc_command(&mut exec, &mut avc_cmd_stream);

        // Deliver a GetElementAttributes response on GetPlayStatus's TxLabel without relying on
        // bt-avctp's TxLabel allocation order.
        let mismatched_resp = GetElementAttributesResponse(MediaAttributeEntries {
            title: Some("a".to_string()),
            ..Default::default()
        })
        .encode_packet()
        .expect("should encode");
        status_command
            .send_response(AvcResponseType::ImplementedStable, &mismatched_resp[..])
            .expect("send mismatched response");

        assert_matches!(
            exec.run_until_stalled(&mut status_fut).expect("should reject mismatched PDU"),
            Err(Error::UnexpectedResponse)
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn avc_passthrough_timeout_preserves_avctp_timeout_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(PeerId(845));
        let remote_control = set_incoming_control_connection(&peer_handle, transport);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_cmd_stream = remote_avc.take_command_stream();

        let payload = [0x44, 0x00]; // Play key press.
        let mut cmd_fut = pin!(peer_handle.send_avc_passthrough(&payload));
        exec.run_until_stalled(&mut cmd_fut).expect_pending("waiting for passthrough response");
        let _unanswered = get_next_avc_command(&mut exec, &mut avc_cmd_stream);

        // Advance past bt-avctp's 1000ms passthrough timeout.
        exec.set_fake_time(zx::MonotonicDuration::from_millis(1010).after_now());
        let _ = exec.wake_expired_timers();
        assert_matches!(
            exec.run_until_stalled(&mut cmd_fut).expect("passthrough should time out"),
            Err(Error::AvctpError(AvctpError::Timeout))
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn vendor_dependent_command_propagates_encode_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (peer_handle, _target_delegate, _profile_requests) = setup_remote_peer(PeerId(847));
        let remote_control = set_incoming_control_connection(&peer_handle, transport);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_cmd_stream = remote_avc.take_command_stream();

        let cmd = GetCurrentPlayerApplicationSettingValueCommand::new(vec![]);
        let mut cmd_fut = pin!(peer_handle.send_vendor_dependent_command(&cmd));
        assert_matches!(
            exec.run_until_stalled(&mut cmd_fut).expect("should fail immediately"),
            Err(Error::PacketError(PacketError::ParameterEncodingError))
        );

        exec.run_until_stalled(&mut avc_cmd_stream.try_next())
            .expect_pending("unencodable command must not be sent");
    }

    #[track_caller]
    pub(crate) fn expect_no_avc_command(
        exec: &mut fasync::TestExecutor,
        command_stream: &mut AvcCommandStream,
    ) {
        exec.run_until_stalled(&mut command_stream.try_next())
            .expect_pending("expected no outgoing AVC command");
    }

    #[track_caller]
    pub(crate) fn expect_register_notification(
        exec: &mut fasync::TestExecutor,
        command_stream: &mut AvcCommandStream,
    ) -> (AvcCommand, RegisterNotificationCommand) {
        let cmd = get_next_avc_command(exec, command_stream);
        let (pdu_id, params) = decode_avc_vendor_command(&cmd).expect("valid vendor command");
        assert_eq!(pdu_id, PduId::RegisterNotification);
        let register =
            RegisterNotificationCommand::decode(params).expect("valid register notification");
        (cmd, register)
    }

    #[track_caller]
    pub(crate) fn send_pos_notification(
        cmd: &AvcCommand,
        response_type: AvcResponseType,
        position_ms: u32,
    ) {
        let packet = PlaybackPosChangedNotificationResponse::new(position_ms)
            .encode_packet()
            .expect("encode playback pos response");
        cmd.send_response(response_type, &packet[..]).expect("send playback pos response");
    }

    #[track_caller]
    pub(crate) fn setup_connected_target_with_events(
        exec: &mut fasync::TestExecutor,
        id: PeerId,
        events: &[NotificationEventId],
    ) -> (RemotePeerHandle, AvcPeer, AvcCommandStream) {
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(id);
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let (remote_avc, avc_stream) =
            connect_control_and_respond_capabilities(exec, &peer_handle, events);

        (peer_handle, remote_avc, avc_stream)
    }

    #[track_caller]
    fn connect_control_and_respond_capabilities(
        exec: &mut fasync::TestExecutor,
        peer_handle: &RemotePeerHandle,
        events: &[NotificationEventId],
    ) -> (AvcPeer, AvcCommandStream) {
        let remote_control = set_incoming_control_connection(peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_stream = remote_avc.take_command_stream();

        let cap_cmd = get_next_avc_command(exec, &mut avc_stream);
        let (pdu_id, _) = decode_avc_vendor_command(&cap_cmd).expect("valid vendor command");
        assert_eq!(pdu_id, PduId::GetCapabilities);
        let raw_events: Vec<u8> = events.iter().map(u8::from).collect();
        let response = GetCapabilitiesResponse::new_events(&raw_events)
            .encode_packet()
            .expect("encode capabilities");
        cap_cmd
            .send_response(AvcResponseType::ImplementedStable, &response[..])
            .expect("send capabilities response");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        (remote_avc, avc_stream)
    }

    #[fuchsia::test]
    fn playback_pos_not_registered_without_subscribers() {
        let mut exec = fasync::TestExecutor::new();
        let (_peer_handle, _remote_avc, mut avc_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(101),
            &[
                NotificationEventId::EventPlaybackStatusChanged,
                NotificationEventId::EventPlaybackPosChanged,
            ],
        );

        let (_status_cmd, register) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackStatusChanged);

        // With zero TRACK_POS subscribers, EventPlaybackPosChanged must not be registered.
        expect_no_avc_command(&mut exec, &mut avc_stream);
    }

    #[fuchsia::test]
    fn playback_pos_registers_on_demand_and_clamps_zero_interval() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _remote_avc, mut avc_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(102),
            &[NotificationEventId::EventPlaybackPosChanged],
        );
        expect_no_avc_command(&mut exec, &mut avc_stream);

        let controller = peer_handle.get_controller();
        let mut subscription = controller.subscribe_position_change(5);

        let (cmd, register) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register.playback_interval(), 5);

        send_pos_notification(&cmd, AvcResponseType::Interim, 1_000);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(1_000));

        // Updating to 0 must clamp to 1 second and wait for CHANGED before re-registering.
        subscription.set_interval(0);
        expect_no_avc_command(&mut exec, &mut avc_stream);

        send_pos_notification(&cmd, AvcResponseType::Changed, 6_000);
        let (cmd2, register2) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register2.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register2.playback_interval(), MIN_PLAYBACK_POS_INTERVAL_SECS);

        // Subscribing with 0 directly from the parked state also clamps to 1 second.
        drop(subscription);
        send_pos_notification(&cmd2, AvcResponseType::Changed, 7_000);
        expect_no_avc_command(&mut exec, &mut avc_stream);

        let _zero_sub = controller.subscribe_position_change(0);
        let (_cmd3, register3) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register3.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register3.playback_interval(), MIN_PLAYBACK_POS_INTERVAL_SECS);
    }

    #[fuchsia::test]
    fn playback_pos_coalesces_multiple_subscribers_and_updates_on_drop() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _remote_avc, mut avc_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(103),
            &[NotificationEventId::EventPlaybackPosChanged],
        );

        let controller = peer_handle.get_controller();
        let sub_slow = controller.subscribe_position_change(10);

        let (cmd1, register1) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register1.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register1.playback_interval(), 10);

        // Adding a faster subscriber while a registration is in flight must not send a second
        // concurrent RegisterNotification for EventPlaybackPosChanged.
        let sub_fast = controller.subscribe_position_change(3);
        expect_no_avc_command(&mut exec, &mut avc_stream);

        send_pos_notification(&cmd1, AvcResponseType::Interim, 2_000);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(2_000));

        send_pos_notification(&cmd1, AvcResponseType::Changed, 12_000);
        let (cmd2, register2) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register2.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register2.playback_interval(), 3);

        // Dropping the faster subscriber preserves the cached position (since slow is still
        // subscribed) and switches the next re-registration back to 10 seconds.
        drop(sub_fast);
        assert_eq!(controller.cached_playback_position(), Some(2_000));
        expect_no_avc_command(&mut exec, &mut avc_stream);

        send_pos_notification(&cmd2, AvcResponseType::Interim, 12_000);
        send_pos_notification(&cmd2, AvcResponseType::Changed, 15_000);
        let (_cmd3, register3) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register3.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register3.playback_interval(), 10);

        drop(sub_slow);
    }

    #[fuchsia::test]
    fn playback_pos_parks_and_clears_cache_when_last_subscriber_drops() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _remote_avc, mut avc_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(104),
            &[NotificationEventId::EventPlaybackPosChanged],
        );

        let controller = peer_handle.get_controller();
        let sub1 = controller.subscribe_position_change(5);

        let (cmd1, register1) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register1.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register1.playback_interval(), 5);

        send_pos_notification(&cmd1, AvcResponseType::Interim, 4_200);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(4_200));

        // Dropping the last subscriber while the registration is still in flight keeps the cached
        // position so a subscriber joining while playback is paused does not starve, and no
        // duplicate RegisterNotification is sent.
        drop(sub1);
        assert_eq!(controller.cached_playback_position(), Some(4_200));

        let sub_paused = controller.subscribe_position_change(8);
        assert_eq!(controller.cached_playback_position(), Some(4_200));
        expect_no_avc_command(&mut exec, &mut avc_stream);

        // Once the last subscriber drops and CHANGED arrives, the stream parks and clears the
        // cached position.
        drop(sub_paused);
        send_pos_notification(&cmd1, AvcResponseType::Changed, 9_200);
        expect_no_avc_command(&mut exec, &mut avc_stream);
        assert_eq!(controller.cached_playback_position(), None);

        // Subscribing again resumes on-demand registration cleanly.
        let sub2 = controller.subscribe_position_change(7);
        let (cmd2, register2) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register2.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register2.playback_interval(), 7);
        send_pos_notification(&cmd2, AvcResponseType::Interim, 9_500);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(9_500));

        // AddressedPlayerChanged rejection also parks and clears cache when no subscribers remain.
        drop(sub2);
        let reject = RejectResponse::new(
            u8::from(&PduId::RegisterNotification),
            StatusCode::AddressedPlayerChanged,
        )
        .encode_packet()
        .expect("encode reject");
        cmd2.send_response(AvcResponseType::Rejected, &reject[..]).expect("send reject");
        expect_no_avc_command(&mut exec, &mut avc_stream);
        assert_eq!(controller.cached_playback_position(), None);

        // Fatal termination of the EventPlaybackPosChanged stream clears any cached position.
        let _sub3 = controller.subscribe_position_change(4);
        let (cmd3, register3) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register3.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register3.playback_interval(), 4);
        send_pos_notification(&cmd3, AvcResponseType::Interim, 10_000);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(10_000));

        let fatal_reject =
            RejectResponse::new(u8::from(&PduId::RegisterNotification), StatusCode::InternalError)
                .encode_packet()
                .expect("encode fatal reject");
        cmd3.send_response(AvcResponseType::Rejected, &fatal_reject[..])
            .expect("send fatal reject");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), None);
    }

    #[fuchsia::test]
    fn playback_pos_reconnect_preserves_active_and_parked_subscriptions() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, remote_avc, mut avc_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(105),
            &[NotificationEventId::EventPlaybackPosChanged],
        );

        let controller = peer_handle.get_controller();
        let sub = controller.subscribe_position_change(6);
        let (cmd1, register1) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register1.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register1.playback_interval(), 6);

        send_pos_notification(&cmd1, AvcResponseType::Interim, 3_000);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(3_000));

        // Disconnect the control channel while a subscription is active.
        drop(cmd1);
        drop(avc_stream);
        drop(remote_avc);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());
        assert_eq!(controller.cached_playback_position(), None);

        // Reconnect after the collision threshold; active subscription re-registers immediately
        // with the coalesced interval.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(5).after_now());
        let (remote_avc2, mut avc_stream2) = connect_control_and_respond_capabilities(
            &mut exec,
            &peer_handle,
            &[NotificationEventId::EventPlaybackPosChanged],
        );
        let (cmd2, register2) = expect_register_notification(&mut exec, &mut avc_stream2);
        assert_eq!(register2.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register2.playback_interval(), 6);

        // Park by dropping the subscription and completing the in-flight registration.
        drop(sub);
        send_pos_notification(&cmd2, AvcResponseType::Changed, 9_000);
        expect_no_avc_command(&mut exec, &mut avc_stream2);

        // Disconnect and reconnect while parked; no registration is sent until a client joins.
        drop(cmd2);
        drop(avc_stream2);
        drop(remote_avc2);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        exec.set_fake_time(zx::MonotonicDuration::from_seconds(5).after_now());
        let (_remote_avc3, mut avc_stream3) = connect_control_and_respond_capabilities(
            &mut exec,
            &peer_handle,
            &[NotificationEventId::EventPlaybackPosChanged],
        );
        expect_no_avc_command(&mut exec, &mut avc_stream3);

        // Subscribing on the reconnected peer registers on demand cleanly.
        let _sub2 = controller.subscribe_position_change(9);
        let (_cmd3, register3) = expect_register_notification(&mut exec, &mut avc_stream3);
        assert_eq!(register3.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        assert_eq!(register3.playback_interval(), 9);
    }

    #[fuchsia::test]
    fn playback_pos_clears_cache_and_waker_when_sibling_notification_fails() {
        let mut exec = fasync::TestExecutor::new();

        // Case 1: Active TRACK_POS subscription with a cached position when a sibling stream fails.
        let (peer_handle, _remote_avc, mut avc_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(106),
            &[
                NotificationEventId::EventPlaybackStatusChanged,
                NotificationEventId::EventPlaybackPosChanged,
            ],
        );
        let (status_cmd, register) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackStatusChanged);

        let controller = peer_handle.get_controller();
        let _sub = controller.subscribe_position_change(5);
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        send_pos_notification(&pos_cmd, AvcResponseType::Interim, 4_500);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(4_500));

        // A fatal rejection on the sibling stream exits pump_notifications without resetting the
        // control connection; cached playback position must still be cleared.
        let fatal_reject =
            RejectResponse::new(u8::from(&PduId::RegisterNotification), StatusCode::InternalError)
                .encode_packet()
                .expect("encode fatal reject");
        status_cmd
            .send_response(AvcResponseType::Rejected, &fatal_reject[..])
            .expect("send fatal reject");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert_eq!(controller.cached_playback_position(), None);
        assert!(peer_handle.peer.read().position_change_waker.is_none());

        // Case 2: Parked EventPlaybackPosChanged stream (waker registered) when a sibling fails.
        let (peer_handle2, _remote_avc2, mut avc_stream2) = setup_connected_target_with_events(
            &mut exec,
            PeerId(107),
            &[
                NotificationEventId::EventPlaybackStatusChanged,
                NotificationEventId::EventPlaybackPosChanged,
            ],
        );
        let (status_cmd2, register2) = expect_register_notification(&mut exec, &mut avc_stream2);
        assert_eq!(register2.event_id(), &NotificationEventId::EventPlaybackStatusChanged);
        assert!(peer_handle2.peer.read().position_change_waker.is_some());

        status_cmd2
            .send_response(AvcResponseType::Rejected, &fatal_reject[..])
            .expect("send fatal reject");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle2.is_control_connected());
        assert!(peer_handle2.peer.read().position_change_waker.is_none());
    }

    #[test_case(AvcResponseType::NotImplemented, None ; "not_implemented")]
    #[test_case(AvcResponseType::Rejected, Some(StatusCode::InvalidParameter) ; "invalid_parameter")]
    #[fuchsia::test]
    fn playback_pos_terminate_clears_cache_while_sibling_remains_active(
        response_type: AvcResponseType,
        reject_status: Option<StatusCode>,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _remote_avc, mut avc_stream) = setup_connected_target_with_events(
            &mut exec,
            PeerId(108),
            &[
                NotificationEventId::EventPlaybackStatusChanged,
                NotificationEventId::EventPlaybackPosChanged,
            ],
        );
        let (status_cmd, register) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackStatusChanged);

        let controller = peer_handle.get_controller();
        let _sub = controller.subscribe_position_change(5);
        let (pos_cmd, register) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register.event_id(), &NotificationEventId::EventPlaybackPosChanged);
        send_pos_notification(&pos_cmd, AvcResponseType::Interim, 4_500);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), Some(4_500));

        // NotImplemented / InvalidParameter map to CommandNotSupported, which terminates only the
        // EventPlaybackPosChanged NotificationStream while pump_notifications continues running
        // for the active sibling stream. This exercises NotificationStream::terminate()'s cache
        // clearing directly without running the pump_notifications cleanup epilogue.
        let payload = reject_status
            .map(|status| {
                RejectResponse::new(u8::from(&PduId::RegisterNotification), status)
                    .encode_packet()
                    .expect("encode reject")
            })
            .unwrap_or_default();
        pos_cmd.send_response(response_type, &payload[..]).expect("send response");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(controller.cached_playback_position(), None);

        // Verify pump_notifications is still running by completing the sibling stream and
        // confirming it re-registers.
        let status_changed =
            PlaybackStatusChangedNotificationResponse::new(PlaybackStatus::Playing)
                .encode_packet()
                .expect("encode playback status");
        status_cmd
            .send_response(AvcResponseType::Changed, &status_changed[..])
            .expect("send playback status changed");
        let (_status_cmd2, register2) = expect_register_notification(&mut exec, &mut avc_stream);
        assert_eq!(register2.event_id(), &NotificationEventId::EventPlaybackStatusChanged);
    }

    #[fuchsia::test]
    fn add_control_listener_delivers_cached_then_live_events() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(1));

        let cached_events = [
            ControllerEvent::PlaybackStatusChanged(PlaybackStatus::Playing),
            ControllerEvent::TrackIdChanged(42),
            ControllerEvent::VolumeChanged(10),
        ];
        for event in &cached_events {
            peer_handle.peer.write().handle_new_controller_notification_event(event.clone());
        }

        let mut event_stream = peer_handle.get_controller().add_event_listener();

        // Send a live event before draining the cached snapshot.
        let live_event = ControllerEvent::PlaybackPosChanged(1000);
        peer_handle.peer.write().handle_new_controller_notification_event(live_event.clone());

        let mut received_cached = Vec::new();
        for _ in 0..cached_events.len() {
            let event = exec
                .run_until_stalled(&mut event_stream.next())
                .expect("cached event ready")
                .expect("stream open");
            received_cached.push(event);
        }
        assert_eq!(received_cached.len(), cached_events.len());
        for expected in &cached_events {
            assert!(received_cached.contains(expected), "missing cached event {expected:?}");
        }

        assert_eq!(
            exec.run_until_stalled(&mut event_stream.next()).expect("live event ready"),
            Some(live_event)
        );

        // Verify a parked consumer wakes up when a subsequent live event arrives.
        let mut next_task = fasync::Task::spawn(async move { event_stream.next().await });
        exec.run_until_stalled(&mut next_task).expect_pending("waiting for live event");
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::AvailablePlayersChanged);
        assert_eq!(
            exec.run_until_stalled(&mut next_task).expect("woken by live event"),
            Some(ControllerEvent::AvailablePlayersChanged)
        );
    }

    #[fuchsia::test]
    fn parked_controller_listener_handles_multiple_pushes_before_repoll() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(1));

        let mut event_stream = peer_handle.get_controller().add_event_listener();
        let mut next_task = fasync::Task::spawn(async move {
            let first = event_stream.next().await;
            (first, event_stream)
        });
        exec.run_until_stalled(&mut next_task).expect_pending("waiting for live event");

        // First push wakes the parked task by taking its stored waker.
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::AvailablePlayersChanged);
        // Second push before re-polling exercises `waker.take()` returning `None`.
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::VolumeChanged(12));

        let (first, mut event_stream) =
            exec.run_until_stalled(&mut next_task).expect("woken by live events");
        assert_eq!(first, Some(ControllerEvent::AvailablePlayersChanged));
        assert_eq!(
            exec.run_until_stalled(&mut event_stream.next()).expect("second event ready"),
            Some(ControllerEvent::VolumeChanged(12))
        );
        exec.run_until_stalled(&mut event_stream.next()).expect_pending("all events drained");
    }

    #[fuchsia::test]
    fn controller_event_stream_coalesces_per_variant_under_backpressure() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(1));

        let mut event_stream = peer_handle.get_controller().add_event_listener();

        // Enqueue a burst of updates for the same variant alongside a distinct variant without
        // polling the consumer.
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::PlaybackPosChanged(0));
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::VolumeChanged(42));
        for pos in 1..=100 {
            peer_handle
                .peer
                .write()
                .handle_new_controller_notification_event(ControllerEvent::PlaybackPosChanged(pos));
        }

        // `PlaybackPosChanged` coalesces to the back of the queue with its latest value while
        // preserving `VolumeChanged` ahead of the newer position updates.
        assert_eq!(
            exec.run_until_stalled(&mut event_stream.next()).expect("volume ready"),
            Some(ControllerEvent::VolumeChanged(42))
        );
        assert_eq!(
            exec.run_until_stalled(&mut event_stream.next()).expect("coalesced pos ready"),
            Some(ControllerEvent::PlaybackPosChanged(100))
        );
        exec.run_until_stalled(&mut event_stream.next()).expect_pending("all events drained");

        // Causal order across variants is preserved: a new position after a track change is
        // delivered after the track change rather than ahead of it.
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::PlaybackPosChanged(5000));
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::TrackIdChanged(99));
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::PlaybackPosChanged(0));
        assert_eq!(
            exec.run_until_stalled(&mut event_stream.next()).expect("track change ready"),
            Some(ControllerEvent::TrackIdChanged(99))
        );
        assert_eq!(
            exec.run_until_stalled(&mut event_stream.next()).expect("new track position ready"),
            Some(ControllerEvent::PlaybackPosChanged(0))
        );
        exec.run_until_stalled(&mut event_stream.next()).expect_pending("all events drained");
    }

    #[fuchsia::test]
    fn stalled_controller_listener_does_not_block_live_listener() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(1));

        let mut stalled_stream = peer_handle.get_controller().add_event_listener();
        let mut live_stream = peer_handle.get_controller().add_event_listener();

        // Never poll `stalled_stream`; `live_stream` should receive every update immediately.
        for pos in 0..20 {
            peer_handle
                .peer
                .write()
                .handle_new_controller_notification_event(ControllerEvent::PlaybackPosChanged(pos));
            assert_eq!(
                exec.run_until_stalled(&mut live_stream.next()).expect("live event ready"),
                Some(ControllerEvent::PlaybackPosChanged(pos))
            );
        }
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::VolumeChanged(7));
        assert_eq!(
            exec.run_until_stalled(&mut live_stream.next()).expect("live volume ready"),
            Some(ControllerEvent::VolumeChanged(7))
        );

        // `stalled_stream` only holds the coalesced latest values for each variant.
        assert_eq!(
            exec.run_until_stalled(&mut stalled_stream.next()).expect("stalled pos ready"),
            Some(ControllerEvent::PlaybackPosChanged(19))
        );
        assert_eq!(
            exec.run_until_stalled(&mut stalled_stream.next()).expect("stalled volume ready"),
            Some(ControllerEvent::VolumeChanged(7))
        );
        exec.run_until_stalled(&mut stalled_stream.next()).expect_pending("stalled drained");
    }

    #[fuchsia::test]
    fn dropped_controller_listener_is_pruned_without_affecting_live_listeners() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(1));

        // Dropping a listener before registering the next one prunes it on registration.
        let dropped_before_register = peer_handle.get_controller().add_event_listener();
        assert_eq!(peer_handle.peer.read().controller_listeners.len(), 1);
        drop(dropped_before_register);

        let dropped_stream = peer_handle.get_controller().add_event_listener();
        assert_eq!(peer_handle.peer.read().controller_listeners.len(), 1);
        let mut live_stream = peer_handle.get_controller().add_event_listener();
        assert_eq!(peer_handle.peer.read().controller_listeners.len(), 2);

        drop(dropped_stream);
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::VolumeChanged(11));

        assert_eq!(peer_handle.peer.read().controller_listeners.len(), 1);
        assert_eq!(
            exec.run_until_stalled(&mut live_stream.next()).expect("live event ready"),
            Some(ControllerEvent::VolumeChanged(11))
        );
    }

    #[fuchsia::test]
    fn dropping_remote_peer_drains_pending_events_then_terminates_stream() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(1));

        // Let `state_watcher` start and downgrade its strong `Arc<RwLock<RemotePeer>>` to `Weak`.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        let mut pending_stream = peer_handle.get_controller().add_event_listener();
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::TrackIdChanged(9));
        peer_handle
            .peer
            .write()
            .handle_new_controller_notification_event(ControllerEvent::VolumeChanged(3));

        // Attach a second listener, drain its initial cache so it parks, and verify sender drop
        // wakes it.
        let mut parked_stream = peer_handle.get_controller().add_event_listener();
        for _ in 0..2 {
            let _ = exec
                .run_until_stalled(&mut parked_stream.next())
                .expect("cached event ready")
                .expect("stream open");
        }
        let mut parked_task = fasync::Task::spawn(async move {
            let item = parked_stream.next().await;
            (item, parked_stream.is_terminated())
        });
        exec.run_until_stalled(&mut parked_task).expect_pending("waiting on open peer");

        drop(peer_handle);

        assert_eq!(
            exec.run_until_stalled(&mut parked_task).expect("woken by peer drop"),
            (None, true)
        );

        // `pending_stream` drains its remaining queued events before terminating.
        assert!(!pending_stream.is_terminated());
        assert_eq!(
            exec.run_until_stalled(&mut pending_stream.next()).expect("first pending ready"),
            Some(ControllerEvent::TrackIdChanged(9))
        );
        assert!(!pending_stream.is_terminated());
        assert_eq!(
            exec.run_until_stalled(&mut pending_stream.next()).expect("second pending ready"),
            Some(ControllerEvent::VolumeChanged(3))
        );
        assert!(!pending_stream.is_terminated());
        assert_eq!(
            exec.run_until_stalled(&mut pending_stream.next()).expect("stream terminated"),
            None
        );
        assert!(pending_stream.is_terminated());
        assert_eq!(
            exec.run_until_stalled(&mut pending_stream.next()).expect("fused stream stays done"),
            None
        );
        assert!(pending_stream.is_terminated());
    }

    #[fuchsia::test]
    fn incoming_commands_recorded_in_inspect() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (mut peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(99));
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);

        // Set controller descriptor so `state_watcher` starts `process_control_stream` and
        // `process_browse_stream` without triggering target-side outgoing setup tasks.
        peer_handle.set_controller_descriptor(AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1
                | AvrcpControllerFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_browse = set_incoming_browse_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let remote_avctp = AvctpPeer::new(remote_browse);
        let mut remote_avc_stream = remote_avc.take_command_stream();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // 1. Incoming passthrough Play press and release.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(2_000_000_000));
        let play_press = [AvcPanelCommand::Play.into_primitive(), 0x00];
        let mut play_press_fut = pin!(remote_avc.send_avc_passthrough_command(&play_press));
        let _ = exec.run_until_stalled(&mut play_press_fut);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(2_500_000_000));
        let play_release = [AvcPanelCommand::Play.into_primitive() | 0x80, 0x00];
        let mut play_release_fut = pin!(remote_avc.send_avc_passthrough_command(&play_release));
        let _ = exec.run_until_stalled(&mut play_release_fut);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // 2. Incoming vendor-dependent Control command (`SetAbsoluteVolume`).
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(3_000_000_000));
        let vol_packet =
            SetAbsoluteVolumeCommand::new(42).expect("valid volume").encode_packet().expect("enc");
        let _vol_resp = remote_avc
            .send_vendor_dependent_command(AvcCommandType::Control, &vol_packet)
            .expect("send volume");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Interleave an outgoing passthrough command to verify `commands` tracks both directions
        // in chronological order.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(3_250_000_000));
        let outgoing_pause = [AvcPanelCommand::Pause.into_primitive(), 0x00];
        let mut outgoing_pause_fut = pin!(peer_handle.send_avc_passthrough(&outgoing_pause));
        exec.run_until_stalled(&mut outgoing_pause_fut).expect_pending("awaiting response");
        let pause_cmd = get_next_avc_command(&mut exec, &mut remote_avc_stream);
        pause_cmd.send_response(AvcResponseType::Accepted, &outgoing_pause).expect("send reply");
        drop(pause_cmd);
        assert_matches!(exec.run_until_stalled(&mut outgoing_pause_fut), Poll::Ready(Ok(())));

        // 3. Incoming `GetPlayStatus` (Status) should be filtered out.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(3_500_000_000));
        let play_status_packet =
            GetPlayStatusCommand::new().encode_packet().expect("encode get play status");
        let _status_resp = remote_avc
            .send_vendor_dependent_command(AvcCommandType::Status, &play_status_packet)
            .expect("send get play status");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // 4. Incoming `RequestContinuingResponse` and `AbortContinuingResponse` should be filtered.
        let cont_packet = RequestContinuingResponseCommand::new(&PduId::GetElementAttributes)
            .encode_packet()
            .expect("encode request continuing");
        let _cont_resp = remote_avc
            .send_vendor_dependent_command(AvcCommandType::Control, &cont_packet)
            .expect("send request continuing");
        let abort_packet = AbortContinuingResponseCommand::new(&PduId::GetElementAttributes)
            .encode_packet()
            .expect("encode abort continuing");
        let _abort_resp = remote_avc
            .send_vendor_dependent_command(AvcCommandType::Control, &abort_packet)
            .expect("send abort continuing");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // 5. Incoming `RegisterNotification` (`EventVolumeChanged` recorded,
        // `EventPlaybackPosChanged` filtered).
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(4_000_000_000));
        let reg_vol_packet =
            RegisterNotificationCommand::new(NotificationEventId::EventVolumeChanged)
                .encode_packet()
                .expect("encode reg volume");
        let _reg_vol_resp = remote_avc
            .send_vendor_dependent_command(AvcCommandType::Notify, &reg_vol_packet)
            .expect("send reg volume");
        let reg_pos_packet = RegisterNotificationCommand::new_position_changed(1)
            .encode_packet()
            .expect("encode reg pos");
        let _reg_pos_resp = remote_avc
            .send_vendor_dependent_command(AvcCommandType::Notify, &reg_pos_packet)
            .expect("send reg pos");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // 6. Incoming browse command (`GetTotalNumberOfItems`) and invalid browse preamble.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));
        let total_cmd = GetTotalNumberOfItemsCommand::new(Scope::MediaPlayerList);
        let mut total_body = vec![0u8; total_cmd.encoded_len()];
        total_cmd.encode(&mut total_body[..]).expect("encode body");
        let browse_preamble =
            BrowsePreamble::new(u8::from(&PduId::GetTotalNumberOfItems), total_body);
        let mut browse_buf = vec![0u8; browse_preamble.encoded_len()];
        browse_preamble.encode(&mut browse_buf[..]).expect("encode browse");
        let _browse_resp = remote_avctp.send_command(&browse_buf).expect("send browse");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(6_000_000_000));
        let _bad_browse_resp =
            remote_avctp.send_command(&[0x00, 0x01, 0x02]).expect("send bad browse");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                commands: {
                    "0": {
                        "@time": 2_000_000_000i64,
                        direction: "received",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: true,
                    },
                    "1": {
                        "@time": 2_500_000_000i64,
                        direction: "received",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: false,
                    },
                    "2": {
                        "@time": 3_000_000_000i64,
                        direction: "received",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Control",
                        command: "SetAbsoluteVolume",
                    },
                    "3": {
                        "@time": 3_250_000_000i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Pause",
                        pressed: true,
                    },
                    "4": {
                        "@time": 4_000_000_000i64,
                        direction: "received",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Notify",
                        command: "RegisterNotification",
                        event_id: "EventVolumeChanged",
                    },
                    "5": {
                        "@time": 5_000_000_000i64,
                        direction: "received",
                        channel: "browse",
                        command: "GetTotalNumberOfItems",
                    },
                    "6": {
                        "@time": 6_000_000_000i64,
                        direction: "received",
                        channel: "browse",
                        error: "InvalidPreamble",
                    },
                },
            },
            metrics: contains {},
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_control_connection_does_not_initiate_browse(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        // Case 1: Browsing-capable descriptors discovered before the incoming control connection.
        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(1));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.set_controller_descriptor(AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1
                | AvrcpControllerFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        let _control_remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
        assert!(!peer_handle.is_browse_connected());

        // Case 2: Incoming control connection arrives before browsing-capable descriptors.
        let (peer_handle2, _target_delegate2, mut profile_server2) = setup_remote_peer(PeerId(2));
        let _control_remote2 = set_incoming_control_connection(&peer_handle2, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        peer_handle2.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle2.set_controller_descriptor(AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1
                | AvrcpControllerFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server2);
        assert!(peer_handle2.is_control_connected());
        assert!(!peer_handle2.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn request_browse_connection_connects_control_then_browse(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(1));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        // First connection request must be for the control channel.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _control_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        // Once control connects, browse is automatically initiated.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(transport);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());

        // Requesting browse again when already connected does not start another connect attempt.
        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn request_browse_connection_while_control_connecting_connects_browse(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(1));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        peer_handle.request_control_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let control_request = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()));

        // While control is Connecting, request a browse connection. It should neither open a
        // duplicate control connection nor a premature browse connection.
        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);

        let _control_remote = control_request.accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(transport);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn simultaneous_control_collision_without_browse_does_not_initiate_browse(
        transport: Transport,
    ) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(123));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let mut remote1 = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Collide within CONNECTION_THRESHOLD.
        exec.set_fake_time((MIN_CONNECTION_EST_TIME / 2).after_now());
        let _ = exec.wake_expired_timers();
        let mut remote2 = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());
        expect_channel_closed(&mut exec, &mut remote1);
        expect_channel_closed(&mut exec, &mut remote2);

        // Control retries after collision.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _remote3 = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Browse was never requested, so it must NOT be initiated after reconnect.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
        assert!(!peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn simultaneous_control_collision_while_connecting_preserves_browse_request(
        transport: Transport,
    ) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(123));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        // Hold outgoing control connect request in flight.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let control_request = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()));

        // Peer opens an incoming control connection while our outgoing attempt is in flight.
        let mut incoming_control = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Outgoing control connection completes, triggering a collision reset.
        let mut outgoing_control = control_request.accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut incoming_control);
        expect_channel_closed(&mut exec, &mut outgoing_control);

        // First reconnect attempt after collision must be control (not a leaked browse timer).
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _control_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Pending browse request must still be honored after control reconnects.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn simultaneous_control_collision_after_connect_preserves_browse_request(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(123));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_browse_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let mut control1 = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Collide before MIN_CONNECTION_EST_TIME while the outgoing browse task is still delayed
        // on its timer (and within CONNECTION_THRESHOLD).
        exec.set_fake_time((MIN_CONNECTION_EST_TIME / 2).after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
        let mut control2 = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut control1);
        expect_channel_closed(&mut exec, &mut control2);

        // Control reconnects first; the prior browse task must have been canceled.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _control3 = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        // Browse reconnects once control is established.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn simultaneous_control_collision_with_connected_browse_reconnects_browse(
        transport: Transport,
    ) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(123));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        let mut control1 = set_incoming_control_connection(&peer_handle, transport);
        let mut browse1 = set_incoming_browse_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(peer_handle.is_browse_connected());

        // Colliding incoming control connection within CONNECTION_THRESHOLD drops both channels.
        exec.set_fake_time((MIN_CONNECTION_EST_TIME / 2).after_now());
        let _ = exec.wake_expired_timers();
        let mut control2 = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut control1);
        expect_channel_closed(&mut exec, &mut control2);
        expect_channel_closed(&mut exec, &mut browse1);

        // Both control and browse should reconnect in order.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _control3 = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse2 = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn incoming_browse_before_control_preserves_in_flight_control_connection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (mut peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(1));
        let (inspect, _metrics_node) = attach_inspect_with_metrics(&mut peer_handle);
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        peer_handle.request_control_connection();
        expect_no_connect(&mut exec, &mut profile_server);

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let control_request = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()));

        // An incoming browse channel arriving while control is still Connecting is dropped
        // without resetting the in-flight control attempt or scheduling browse.
        let mut remote_browse = set_incoming_browse_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        expect_channel_closed(&mut exec, &mut remote_browse);

        assert_data_tree!(@executor exec, inspect, root: {
            peer: contains {
                control: "Connecting",
                browse: "Disconnected",
            },
            metrics: contains {
                connection_errors: 1u64,
                control_connections: 0u64,
                browse_connections: 0u64,
            }
        });

        // Accepting the in-flight control request completes control cleanly and does NOT trigger
        // an outgoing browse connection.
        let mut control_remote = control_request.accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        expect_channel_writable(&mut exec, &mut control_remote);

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
        assert!(!peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn send_browse_command_while_control_connected_initiates_browse(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(1));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let _control_remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());

        // Sending a browse command while browse is disconnected returns RemoteNotFound and
        // schedules an outgoing browse connection attempt.
        let mut send_fut =
            pin!(peer_handle.send_browse_command(u8::from(&PduId::GetFolderItems), &[]));
        assert_matches!(
            exec.run_until_stalled(&mut send_fut),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn browse_disconnect_clears_browsable_player(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000000000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(842));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let _remote_control = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        let remote_browse = set_incoming_browse_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let remote_browse_peer = AvctpPeer::new(remote_browse);
        let mut remote_browse_commands = remote_browse_peer.take_command_stream();

        // Complete post-browse setup to populate `browsable_player`. Scope commands so their
        // `Arc` references to the remote `AvctpPeer` drop before we close the browse channel.
        {
            let cmd = get_next_avctp_command(&mut exec, &mut remote_browse_commands);
            let _ = decode_avctp_command(&cmd, PduId::GetFolderItems);
            let mock_players = vec![BrowseableItem::MediaPlayer(MediaPlayerItem::new(
                1,
                1,
                1,
                PlaybackStatus::Playing,
                [0x0000000000B7016F, 0x02000000000000],
                "player 1".to_string(),
            ))];
            let players_resp = GetFolderItemsResponse::new_success(1, mock_players);
            send_avctp_response(PduId::GetFolderItems, &players_resp, &cmd);
        }
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        {
            let cmd = get_next_avctp_command(&mut exec, &mut remote_browse_commands);
            let _ = decode_avctp_command(&cmd, PduId::SetBrowsedPlayer);
            let set_resp = SetBrowsedPlayerResponse::new_success(1, 0, vec![])
                .expect("should not return error");
            send_avctp_response(PduId::SetBrowsedPlayer, &set_resp, &cmd);
        }
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.get_browsable_player().is_some());

        // Drop the remote browse channel to close browsing while keeping control open.
        drop(remote_browse_commands);
        drop(remote_browse_peer);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        assert!(peer_handle.is_control_connected());
        assert!(!peer_handle.is_browse_connected());
        assert!(peer_handle.get_browsable_player().is_none());

        // Disconnecting the browse channel must not schedule an automatic reconnect.
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn send_avc_passthrough_responses(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(1));
        let (local_avc, remote_avc) = create_test_channels(transport);
        let remote_avc_peer = AvcPeer::new(remote_avc);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        peer_handle.set_control_connection(AvcPeer::new(local_avc));

        let payload = [AvcPanelCommand::Play.into_primitive(), 0x00];

        // Accepted -> Ok(())
        {
            let mut fut = pin!(peer_handle.send_avc_passthrough(&payload));
            exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
            let cmd = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(cmd.body(), &payload);
            cmd.send_response(AvcResponseType::Accepted, &[]).expect("send response");
            assert_matches!(exec.run_until_stalled(&mut fut).expect("ready"), Ok(()));
        }

        // NotImplemented -> Err(Error::CommandNotSupported)
        {
            let mut fut = pin!(peer_handle.send_avc_passthrough(&payload));
            exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
            let cmd = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(cmd.body(), &payload);
            cmd.send_response(AvcResponseType::NotImplemented, &[]).expect("send response");
            assert_matches!(
                exec.run_until_stalled(&mut fut).expect("ready"),
                Err(Error::CommandNotSupported)
            );
        }

        // Rejected -> Err(Error::CommandFailed)
        {
            let mut fut = pin!(peer_handle.send_avc_passthrough(&payload));
            exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
            let cmd = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(cmd.body(), &payload);
            cmd.send_response(AvcResponseType::Rejected, &[]).expect("send response");
            assert_matches!(
                exec.run_until_stalled(&mut fut).expect("ready"),
                Err(Error::CommandFailed)
            );
        }

        // Unhandled response -> Err(Error::UnexpectedResponse)
        {
            let mut fut = pin!(peer_handle.send_avc_passthrough(&payload));
            exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
            let cmd = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            assert_eq!(cmd.body(), &payload);
            cmd.send_response(AvcResponseType::ImplementedStable, &[]).expect("send response");
            assert_matches!(
                exec.run_until_stalled(&mut fut).expect("ready"),
                Err(Error::UnexpectedResponse)
            );
        }

        // Timeout -> Err(Error::AvctpError(bt_avctp::Error::Timeout))
        {
            let mut fut = pin!(peer_handle.send_avc_passthrough(&payload));
            exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
            let _cmd = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            exec.set_fake_time(zx::MonotonicDuration::from_seconds(2).after_now());
            let _ = exec.wake_expired_timers();
            assert_matches!(
                exec.run_until_stalled(&mut fut).expect("ready"),
                Err(Error::AvctpError(bt_avctp::Error::Timeout))
            );
        }

        // PeerDisconnected -> Err(Error::AvctpError(bt_avctp::Error::PeerDisconnected))
        {
            let mut fut = pin!(peer_handle.send_avc_passthrough(&payload));
            exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
            let cmd = get_next_avc_command(&mut exec, &mut avc_cmd_stream);
            drop(cmd);
            drop(avc_cmd_stream);
            drop(remote_avc_peer);
            assert_matches!(
                exec.run_until_stalled(&mut fut).expect("ready"),
                Err(Error::AvctpError(bt_avctp::Error::PeerDisconnected))
            );
        }
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn vendor_dependent_command_peer_disconnect_returns_peer_disconnected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(2));
        let (local_avc, remote_avc) = create_test_channels(transport);
        let remote_avc_peer = AvcPeer::new(remote_avc);
        let mut avc_cmd_stream = remote_avc_peer.take_command_stream();
        peer_handle.set_control_connection(AvcPeer::new(local_avc));

        let cmd = GetPlayStatusCommand::new();
        let mut fut = pin!(peer_handle.send_vendor_dependent_command(&cmd));
        exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
        let received = get_next_avc_command(&mut exec, &mut avc_cmd_stream);

        drop(received);
        drop(avc_cmd_stream);
        drop(remote_avc_peer);
        assert_matches!(
            exec.run_until_stalled(&mut fut).expect("ready"),
            Err(Error::AvctpError(AvctpError::PeerDisconnected))
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn browse_command_peer_disconnect_returns_peer_disconnected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(3));
        let (local_avc, _remote_avc) = create_test_channels(transport);
        peer_handle.set_control_connection(AvcPeer::new(local_avc));
        let (local_browse, remote_browse) = create_test_channels(transport);
        let remote_avctp_peer = AvctpPeer::new(remote_browse);
        let mut avctp_cmd_stream = remote_avctp_peer.take_command_stream();
        peer_handle.set_browse_connection(local_browse);

        let mut fut = pin!(peer_handle.send_browse_command(u8::from(&PduId::GetFolderItems), &[]));
        exec.run_until_stalled(&mut fut).expect_pending("should wait for response");
        let received = get_next_avctp_command(&mut exec, &mut avctp_cmd_stream);

        drop(received);
        drop(avctp_cmd_stream);
        drop(remote_avctp_peer);
        assert_matches!(
            exec.run_until_stalled(&mut fut).expect("ready"),
            Err(Error::AvctpError(AvctpError::PeerDisconnected))
        );
    }

    #[test_case(AvcCommandType::Control, AvcResponseType::Accepted ; "control_accepted")]
    #[test_case(AvcCommandType::Status, AvcResponseType::ImplementedStable ; "status_stable")]
    #[test_case(AvcCommandType::Notify, AvcResponseType::Interim ; "notify_interim")]
    #[test_case(AvcCommandType::SpecificInquiry, AvcResponseType::ImplementedStable ; "specific_inquiry_stable")]
    #[test_case(AvcCommandType::GeneralInquiry, AvcResponseType::ImplementedStable ; "general_inquiry_stable")]
    #[fuchsia::test]
    fn send_vendor_dependent_command_types(
        command_type: AvcCommandType,
        response_type: AvcResponseType,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(78));
        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_stream = remote_avc.take_command_stream();

        let request_payload = [0x11, 0x22];
        let raw_cmd =
            RawVendorDependentPacket::new(command_type, PduId::GetPlayStatus, &request_payload);
        let mut send_fut = pin!(peer_handle.send_vendor_dependent_command(&raw_cmd));
        exec.run_until_stalled(&mut send_fut).expect_pending("awaiting peer response");

        let received = get_next_avc_command(&mut exec, &mut avc_stream);
        assert_eq!(received.avc_header().packet_type(), AvcPacketType::Command(command_type));
        let (pdu_id, body) = decode_avc_vendor_command(&received).expect("valid vendor command");
        assert_eq!(pdu_id, PduId::GetPlayStatus);
        assert_eq!(body, &request_payload);

        let response_payload = [0xaa, 0xbb, 0xcc];
        let resp_packet =
            RawVendorDependentPacket::new(command_type, PduId::GetPlayStatus, &response_payload)
                .encode_packet()
                .expect("encode response");
        received.send_response(response_type, &resp_packet).expect("send response");

        let result = exec.run_until_stalled(&mut send_fut).expect("response ready");
        assert_matches!(result, Ok(bytes) if bytes == response_payload);
    }

    #[fuchsia::test]
    fn send_vendor_dependent_command_control_skips_interim_and_rejects_mismatched_response() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(79));
        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_stream = remote_avc.take_command_stream();

        // Control command ignores Interim and resolves on Accepted.
        let control_cmd = RawVendorDependentPacket::new(
            AvcCommandType::Control,
            PduId::SetAbsoluteVolume,
            &[0x40],
        );
        let mut control_fut = pin!(peer_handle.send_vendor_dependent_command(&control_cmd));
        exec.run_until_stalled(&mut control_fut).expect_pending("awaiting response");

        let received = get_next_avc_command(&mut exec, &mut avc_stream);
        assert_eq!(
            received.avc_header().packet_type(),
            AvcPacketType::Command(AvcCommandType::Control)
        );
        let interim_packet = RawVendorDependentPacket::new(
            AvcCommandType::Control,
            PduId::SetAbsoluteVolume,
            &[0x00],
        )
        .encode_packet()
        .expect("encode interim");
        received.send_response(AvcResponseType::Interim, &interim_packet).expect("send interim");
        exec.run_until_stalled(&mut control_fut)
            .expect_pending("control should continue waiting after interim");

        let accepted_packet = RawVendorDependentPacket::new(
            AvcCommandType::Control,
            PduId::SetAbsoluteVolume,
            &[0x40],
        )
        .encode_packet()
        .expect("encode accepted");
        received.send_response(AvcResponseType::Accepted, &accepted_packet).expect("send accepted");
        let result = exec.run_until_stalled(&mut control_fut).expect("should complete");
        assert_matches!(result, Ok(bytes) if bytes == [0x40]);

        // Status command rejects Accepted as UnexpectedResponse.
        let status_cmd =
            RawVendorDependentPacket::new(AvcCommandType::Status, PduId::GetPlayStatus, &[]);
        let mut status_fut = pin!(peer_handle.send_vendor_dependent_command(&status_cmd));
        exec.run_until_stalled(&mut status_fut).expect_pending("awaiting response");

        let received = get_next_avc_command(&mut exec, &mut avc_stream);
        let resp_packet =
            RawVendorDependentPacket::new(AvcCommandType::Status, PduId::GetPlayStatus, &[0x01])
                .encode_packet()
                .expect("encode response");
        received.send_response(AvcResponseType::Accepted, &resp_packet).expect("send response");
        let result = exec.run_until_stalled(&mut status_fut).expect("should complete");
        assert_matches!(result, Err(Error::UnexpectedResponse));
    }

    #[test_case(AvcCommandType::SpecificInquiry ; "specific_inquiry")]
    #[test_case(AvcCommandType::GeneralInquiry ; "general_inquiry")]
    #[fuchsia::test]
    fn send_vendor_dependent_command_inquiry_rejects_interim(command_type: AvcCommandType) {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(80));
        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_stream = remote_avc.take_command_stream();

        let inquiry_cmd = RawVendorDependentPacket::new(command_type, PduId::GetCapabilities, &[]);
        let mut inquiry_fut = pin!(peer_handle.send_vendor_dependent_command(&inquiry_cmd));
        exec.run_until_stalled(&mut inquiry_fut).expect_pending("awaiting response");

        let received = get_next_avc_command(&mut exec, &mut avc_stream);
        assert_eq!(received.avc_header().packet_type(), AvcPacketType::Command(command_type));
        let interim_packet =
            RawVendorDependentPacket::new(command_type, PduId::GetCapabilities, &[0x01])
                .encode_packet()
                .expect("encode interim");
        received.send_response(AvcResponseType::Interim, &interim_packet).expect("send interim");

        let result = exec.run_until_stalled(&mut inquiry_fut).expect("should fail on interim");
        assert_matches!(result, Err(Error::UnexpectedResponse));
    }

    #[fuchsia::test]
    fn send_vendor_dependent_command_notify_releases_transaction_after_interim() {
        let mut exec = fasync::TestExecutor::new();
        let (peer_handle, _target_delegate, _profile_server) = setup_remote_peer(PeerId(81));
        let remote_control = set_incoming_control_connection(&peer_handle, Transport::Socket);
        let remote_avc = AvcPeer::new(remote_control);
        let mut avc_stream = remote_avc.take_command_stream();

        let received_notify = {
            let notify_cmd = RawVendorDependentPacket::new(
                AvcCommandType::Notify,
                PduId::RegisterNotification,
                &[0x01, 0x00, 0x00, 0x00, 0x00],
            );
            let mut notify_fut = pin!(peer_handle.send_vendor_dependent_command(&notify_cmd));
            exec.run_until_stalled(&mut notify_fut).expect_pending("awaiting interim response");

            let received_notify = get_next_avc_command(&mut exec, &mut avc_stream);
            assert_eq!(
                received_notify.avc_header().packet_type(),
                AvcPacketType::Command(AvcCommandType::Notify)
            );
            let interim_payload = [0x01, 0x02];
            let interim_packet = RawVendorDependentPacket::new(
                AvcCommandType::Notify,
                PduId::RegisterNotification,
                &interim_payload,
            )
            .encode_packet()
            .expect("encode interim");
            received_notify
                .send_response(AvcResponseType::Interim, &interim_packet)
                .expect("send interim");

            let result = exec.run_until_stalled(&mut notify_fut).expect("interim ready");
            assert_matches!(result, Ok(bytes) if bytes == interim_payload);
            received_notify
        };

        // Start a subsequent command before the remote delivers a deferred CHANGED response for
        // the released Notify transaction. The late CHANGED response should be ignored without
        // disrupting the in-flight command.
        let status_cmd =
            RawVendorDependentPacket::new(AvcCommandType::Status, PduId::GetPlayStatus, &[]);
        let mut status_fut = pin!(peer_handle.send_vendor_dependent_command(&status_cmd));
        exec.run_until_stalled(&mut status_fut).expect_pending("awaiting status response");

        let received_status = get_next_avc_command(&mut exec, &mut avc_stream);
        assert_eq!(
            received_status.avc_header().packet_type(),
            AvcPacketType::Command(AvcCommandType::Status)
        );

        let changed_packet = RawVendorDependentPacket::new(
            AvcCommandType::Notify,
            PduId::RegisterNotification,
            &[0x01, 0x03],
        )
        .encode_packet()
        .expect("encode changed");
        received_notify
            .send_response(AvcResponseType::Changed, &changed_packet)
            .expect("send changed");
        exec.run_until_stalled(&mut status_fut)
            .expect_pending("late changed response should be ignored");

        let status_payload = [0xaa, 0xbb];
        let status_resp = RawVendorDependentPacket::new(
            AvcCommandType::Status,
            PduId::GetPlayStatus,
            &status_payload,
        )
        .encode_packet()
        .expect("encode status response");
        received_status
            .send_response(AvcResponseType::ImplementedStable, &status_resp)
            .expect("send status response");

        let result = exec.run_until_stalled(&mut status_fut).expect("status response ready");
        assert_matches!(result, Ok(bytes) if bytes == status_payload);
    }

    /// Verifies that base back-off doubles from 1 s to 32 s, caps at 60 s, and stays positive at
    /// the `i64::BITS - 2` shift boundary (failure counts 63, 64, and `u32::MAX`).
    #[fuchsia::test]
    fn control_connect_backoff_base_delay_doubles_and_caps() {
        assert_eq!(ControlConnectBackoff::base_delay(0), zx::MonotonicDuration::ZERO);
        assert_eq!(ControlConnectBackoff::base_delay(1), zx::MonotonicDuration::from_seconds(1));
        assert_eq!(ControlConnectBackoff::base_delay(2), zx::MonotonicDuration::from_seconds(2));
        assert_eq!(ControlConnectBackoff::base_delay(3), zx::MonotonicDuration::from_seconds(4));
        assert_eq!(ControlConnectBackoff::base_delay(4), zx::MonotonicDuration::from_seconds(8));
        assert_eq!(ControlConnectBackoff::base_delay(5), zx::MonotonicDuration::from_seconds(16));
        assert_eq!(ControlConnectBackoff::base_delay(6), zx::MonotonicDuration::from_seconds(32));
        assert_eq!(ControlConnectBackoff::base_delay(7), zx::MonotonicDuration::from_seconds(60));
        assert_eq!(ControlConnectBackoff::base_delay(20), zx::MonotonicDuration::from_seconds(60));
        // 63 yields shift 62 (`i64::BITS - 2`); 64 would shift into the sign bit without clamping.
        assert_eq!(ControlConnectBackoff::base_delay(63), zx::MonotonicDuration::from_seconds(60));
        assert_eq!(ControlConnectBackoff::base_delay(64), zx::MonotonicDuration::from_seconds(60));
        assert_eq!(
            ControlConnectBackoff::base_delay(u32::MAX),
            zx::MonotonicDuration::from_seconds(60)
        );
    }

    /// Verifies that repeated rejected control reconnects triggered by commands back off
    /// exponentially up to 60 s with equal jitter in `[base/2, base]`, suppress vendor-dependent
    /// and passthrough commands during the cooldown window, and retry once it expires.
    #[fuchsia::test]
    fn control_reconnect_backs_off_exponentially_and_caps_at_60s() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(901));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });

        let expected_base_secs = [1i64, 2, 4, 8, 16, 32, 60, 60];
        let play_status_cmd = GetPlayStatusCommand::new();
        let passthrough_play = [AvcPanelCommand::Play.into_primitive(), 0x00];

        for (failure_count, base_secs) in (1u32..).zip(expected_base_secs) {
            // Trigger an outbound control reconnect via a command while disconnected.
            assert_matches!(
                exec.run_until_stalled(&mut pin!(
                    peer_handle.send_vendor_dependent_command(&play_status_cmd)
                )),
                Poll::Ready(Err(Error::RemoteNotFound))
            );
            expect_no_connect(&mut exec, &mut profile_server);

            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();

            expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            assert!(!peer_handle.is_control_connected());

            let failure_time = exec.now();
            let base = zx::MonotonicDuration::from_seconds(base_secs);
            let min_expected = zx::MonotonicDuration::from_nanos(base.into_nanos() / 2);
            {
                let peer = peer_handle.peer.read();
                assert_eq!(peer.control_connect_backoff.consecutive_failures, failure_count);
                let remaining = peer
                    .control_connect_backoff
                    .remaining(failure_time)
                    .expect("back-off should be active immediately after failure");
                assert!(
                    remaining >= min_expected && remaining <= base,
                    "tier {} remaining {:?} outside [{:?}, {:?}]",
                    failure_count,
                    remaining,
                    min_expected,
                    base
                );
            }

            // Within the guaranteed minimum jittered window (`base / 2`), repeated command-driven
            // reconnects must be suppressed and spawn no L2CAP connect task.
            let inside_cooldown =
                failure_time + min_expected - zx::MonotonicDuration::from_millis(1);
            exec.set_fake_time(inside_cooldown);
            let _ = exec.wake_expired_timers();
            assert_matches!(
                exec.run_until_stalled(&mut pin!(
                    peer_handle.send_vendor_dependent_command(&play_status_cmd)
                )),
                Poll::Ready(Err(Error::RemoteNotFound))
            );
            assert_matches!(
                exec.run_until_stalled(&mut pin!(
                    peer_handle.send_avc_passthrough(&passthrough_play)
                )),
                Poll::Ready(Err(Error::RemoteNotFound))
            );
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

            // Even after advancing past MAX_CONNECTION_EST_TIME, no connect request should arrive
            // because the calls inside the cooldown window did not schedule `make_connection`.
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            expect_no_connect(&mut exec, &mut profile_server);

            // Advance past the full base back-off window so the next iteration is guaranteed
            // eligible to retry.
            let after_cooldown = failure_time + base;
            if exec.now() < after_cooldown {
                exec.set_fake_time(after_cooldown);
                let _ = exec.wake_expired_timers();
            }
        }
    }

    /// Verifies that an incoming control connection clears active back-off so a later disconnect
    /// allows an immediate command-driven reconnect without waiting for the prior cooldown.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn control_reconnect_backoff_resets_on_incoming_connection(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(902));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let play_status_cmd = GetPlayStatusCommand::new();

        // Drive 3 consecutive command-driven failures so back-off reaches the [2s, 4s] window.
        for base_secs in [1i64, 2, 4] {
            assert_matches!(
                exec.run_until_stalled(&mut pin!(
                    peer_handle.send_vendor_dependent_command(&play_status_cmd)
                )),
                Poll::Ready(Err(Error::RemoteNotFound))
            );
            expect_no_connect(&mut exec, &mut profile_server);
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

            if base_secs < 4 {
                exec.set_fake_time(zx::MonotonicDuration::from_seconds(base_secs).after_now());
                let _ = exec.wake_expired_timers();
            }
        }

        // Immediately after failure #3, command-driven reconnect attempts are suppressed for at
        // least 2s.
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);

        // Peer initiates an incoming control connection while we are still in back-off.
        let remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 0);

        // When that connection later closes, back-off has been reset so a new command-driven
        // reconnect attempt is allowed immediately without waiting for the prior back-off window.
        drop(remote);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _remote2 =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
    }

    /// Verifies that a successful outbound control connection resets back-off so a subsequent
    /// failure restarts at the initial 1 s tier instead of escalating to tier 2.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn control_reconnect_backoff_resets_on_outbound_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(903));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let play_status_cmd = GetPlayStatusCommand::new();

        // First attempt fails -> enters [0.5s, 1s] back-off.
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Wait past the 1s back-off window, then succeed on the outbound attempt.
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
        let _ = exec.wake_expired_timers();
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let remote =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 0);

        // Drop the connection and verify the next failure starts back at the 1s tier (not 2s).
        drop(remote);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Advancing 1s (tier 1 cap) is sufficient to retry again; if back-off had not reset,
        // tier 2 would have required up to 2s and could still suppress at 1s.
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 1);
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
        let _ = exec.wake_expired_timers();
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _remote2 =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
    }

    /// Verifies that SDP rediscovery of either a Target or Controller descriptor resets stale
    /// back-off so a reconnecting peer can establish a control channel without waiting out an old
    /// cooldown window.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn control_reconnect_backoff_resets_on_sdp_rediscovery(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(904));
        let target_desc = AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        };
        let controller_desc = AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        };
        peer_handle.set_target_descriptor(target_desc);
        let play_status_cmd = GetPlayStatusCommand::new();

        // Drive 4 consecutive failures so back-off enters the [4s, 8s] window.
        for base_secs in [1i64, 2, 4, 8] {
            assert_matches!(
                exec.run_until_stalled(&mut pin!(
                    peer_handle.send_vendor_dependent_command(&play_status_cmd)
                )),
                Poll::Ready(Err(Error::RemoteNotFound))
            );
            expect_no_connect(&mut exec, &mut profile_server);
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

            if base_secs < 8 {
                exec.set_fake_time(zx::MonotonicDuration::from_seconds(base_secs).after_now());
                let _ = exec.wake_expired_timers();
            }
        }
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 4);

        // Confirm command-driven reconnect is currently suppressed during back-off.
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);

        // Simulate SDP target rediscovery after BR/EDR reconnect -> clears back-off immediately.
        peer_handle.set_target_descriptor(target_desc);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 0);
        assert!(peer_handle.peer.read().control_connect_backoff.remaining(exec.now()).is_none());

        // Subsequent command-driven reconnect now fires without waiting out the old cooldown.
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 1);

        // Simulate SDP controller rediscovery -> also clears back-off immediately.
        peer_handle.set_controller_descriptor(controller_desc);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 0);
        assert!(peer_handle.peer.read().control_connect_backoff.remaining(exec.now()).is_none());

        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _remote =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
    }

    /// Verifies that explicit `request_control_connection` and `request_browse_connection` session
    /// setup calls bypass stale back-off (even beyond the 5 s FIDL timeout) and initiate an
    /// outbound control connect right away.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn explicit_control_and_browse_connection_requests_bypass_backoff(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(905));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let play_status_cmd = GetPlayStatusCommand::new();

        // Drive 4 consecutive failures so back-off reaches [4s, 8s] (exceeding the 5s FIDL setup
        // timeout in service.rs).
        for base_secs in [1i64, 2, 4, 8] {
            assert_matches!(
                exec.run_until_stalled(&mut pin!(
                    peer_handle.send_vendor_dependent_command(&play_status_cmd)
                )),
                Poll::Ready(Err(Error::RemoteNotFound))
            );
            expect_no_connect(&mut exec, &mut profile_server);
            exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
            let _ = exec.wake_expired_timers();
            expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

            if base_secs < 8 {
                exec.set_fake_time(zx::MonotonicDuration::from_seconds(base_secs).after_now());
                let _ = exec.wake_expired_timers();
            }
        }
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 4);

        // An explicit GetControllerForTarget request must bypass stale back-off immediately.
        peer_handle.request_control_connection();
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 0);
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let remote =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Disconnect and trigger a failure to enter back-off again, then verify an explicit
        // GetBrowseControllerForTarget request also bypasses stale back-off for control setup.
        drop(remote);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 1);

        peer_handle.request_browse_connection();
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 0);
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _remote2 = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    /// Verifies that browse commands sent while disconnected respect active control back-off
    /// instead of triggering outbound control connects during cooldown, and schedule a connect
    /// once the back-off window expires.
    #[fuchsia::test]
    fn browse_command_suppresses_control_reconnect_during_backoff() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(906));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1 | AvrcpTargetFeatures::SUPPORTSBROWSING,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let play_status_cmd = GetPlayStatusCommand::new();

        // Fail one outbound control connect to enter the [0.5 s, 1 s] back-off window.
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_connect_request(&mut exec, &mut profile_server).reject(ErrorCode::Failed);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let failure_time = exec.now();

        // A browse command inside the minimum cooldown (499 ms < 500 ms) must not schedule a new
        // outbound control connect or leave a pending browse connect queued.
        exec.set_fake_time(failure_time + zx::MonotonicDuration::from_millis(499));
        let _ = exec.wake_expired_timers();
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_browse_command(u8::from(&PduId::GetFolderItems), &[])
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.peer.read().attempt_browse_connection);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        expect_no_connect(&mut exec, &mut profile_server);

        // Once the full 1 s back-off expires, a browse command may trigger an outbound control
        // connect again.
        let after_cooldown = failure_time + zx::MonotonicDuration::from_seconds(1);
        if exec.now() < after_cooldown {
            exec.set_fake_time(after_cooldown);
            let _ = exec.wake_expired_timers();
        }
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_browse_command(u8::from(&PduId::GetFolderItems), &[])
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP.into()))
            .accept_with_transport(Transport::Socket);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _browse_remote = expect_connect_request(&mut exec, &mut profile_server)
            .assert_channel(ConnectChannel::L2CapPsm(Psm::AVCTP_BROWSE.into()))
            .accept_with_transport(Transport::Socket);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_browse_connected());
    }

    /// Verifies that a stale outbound `ConnectError::Protocol` failing after an incoming control
    /// connection has already succeeded leaves the incoming channel connected and does not arm
    /// reconnect back-off.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn stale_outbound_connect_failure_does_not_arm_backoff(transport: Transport) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_000_000_000));

        let (peer_handle, _target_delegate, mut profile_server) = setup_remote_peer(PeerId(907));
        peer_handle.set_target_descriptor(AvrcpService::Target {
            features: AvrcpTargetFeatures::CATEGORY1,
            psm: Psm::AVCTP,
            protocol_version: AvrcpProtocolVersion(1, 6),
        });
        let play_status_cmd = GetPlayStatusCommand::new();

        // Start an outbound control connect and hold its FIDL request open in `Connecting` state.
        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let pending_connect = expect_connect_request(&mut exec, &mut profile_server);

        // An incoming control connection completes before the outbound attempt fails.
        let remote = set_incoming_control_connection(&peer_handle, transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());

        // Rejecting the now-stale outbound attempt must not drop the active channel or record a
        // back-off failure.
        pending_connect.reject(ErrorCode::Failed);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
        assert_eq!(peer_handle.peer.read().control_connect_backoff.consecutive_failures, 0);
        assert!(peer_handle.peer.read().control_connect_backoff.remaining(exec.now()).is_none());

        // Dropping the incoming channel lets the next command reconnect immediately with no
        // cooldown delay.
        drop(remote);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!peer_handle.is_control_connected());

        assert_matches!(
            exec.run_until_stalled(&mut pin!(
                peer_handle.send_vendor_dependent_command(&play_status_cmd)
            )),
            Poll::Ready(Err(Error::RemoteNotFound))
        );
        expect_no_connect(&mut exec, &mut profile_server);
        exec.set_fake_time(MAX_CONNECTION_EST_TIME.after_now());
        let _ = exec.wake_expired_timers();
        let _remote2 =
            expect_connect_request(&mut exec, &mut profile_server).accept_with_transport(transport);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(peer_handle.is_control_connected());
    }
}
