// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::convert::Infallible;
use std::num::NonZeroU32;
use std::pin::pin;
use std::sync::Arc;

use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_endpoint as fusb_endpoint;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fidl_fuchsia_hardware_usb_request as fusb_request;
use fuchsia_async::scope::ScopeActiveGuard;
use fuchsia_async::{JoinHandle, Timer};
use futures::future::FusedFuture;
use futures::stream::Fuse;
use futures::{FutureExt as _, StreamExt as _};
use log::{error, warn};
use usb::{AlternateSetting, EndpointAddress, InterfaceNumber, SetupRequestType};
use zerocopy::byteorder::little_endian::{U16, U32};
use zerocopy::{FromBytes, IntoBytes};

use crate::UsbNcmState;
use crate::cdc::{
    CdcRequest, MIN_NTB_INPUT_SIZE, NCM_SPEED, NTB_FORMAT_16, NcmNtbInputSize, NcmParameters,
    NetworkConnectionState, USB_TYPE_CLASS_INTERFACE_IN, USB_TYPE_CLASS_INTERFACE_OUT,
    UsbCdcNotification, UsbCdcSpeedChangeNotification, bulk_endpoint_config, int_endpoint_config,
};
use crate::endpoint::{
    self, CANCEL_IDLE_WAIT_TIMEOUT, CancelOutcome, CompletionKind, IntInEndpoint, MakeRequestError,
};

/// USB function lifecycle state across `SetConfigured` and data-interface `SetInterface`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum UsbLinkState {
    #[default]
    Unconfigured,
    ConfiguredAlt0,
    OnlineAlt1,
}

impl UsbLinkState {
    pub(crate) const fn is_configured(self) -> bool {
        matches!(self, Self::ConfiguredAlt0 | Self::OnlineAlt1)
    }

    pub(crate) const fn is_online(self) -> bool {
        matches!(self, Self::OnlineAlt1)
    }
}

/// Deferred Interrupt IN notification state when the Interrupt IN VMO pool is temporarily full.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
enum PendingIntNotify {
    #[default]
    None,
    /// Send `CONNECTION_SPEED_CHANGE` followed by `NETWORK_CONNECTION(1)` (CDC NCM 1.0 §7.1).
    SpeedAndConnection,
    /// Send `NETWORK_CONNECTION` matching the current `UsbLinkState` (entered on Alt 0 disconnect,
    /// or after `SpeedAndConnection` queues `CONNECTION_SPEED_CHANGE`).
    Connection,
}

/// Typed USB control-IN reply payload, avoiding per-transfer heap allocations and byte copies.
enum ControlReply {
    Empty,
    NtbParameters(NcmParameters),
    NtbFormat(U16),
    NtbInputSize(NcmNtbInputSize),
    NtbInputSizeShort(U32),
}

impl ControlReply {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::NtbParameters(params) => params.as_bytes(),
            Self::NtbFormat(format) => format.as_bytes(),
            Self::NtbInputSize(size) => size.as_bytes(),
            Self::NtbInputSizeShort(size) => size.as_bytes(),
        }
    }
}

/// Valid alternate settings for the CDC-NCM data interface (CDC NCM 1.0 §5.3).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DataAltSetting {
    /// Inactive data interface (no bulk endpoints).
    Alt0,
    /// Active data interface (Bulk IN + Bulk OUT enabled).
    Alt1,
}

impl TryFrom<AlternateSetting> for DataAltSetting {
    type Error = zx::Status;

    fn try_from(value: AlternateSetting) -> Result<Self, Self::Error> {
        match value.get() {
            0 => Ok(Self::Alt0),
            1 => Ok(Self::Alt1),
            _ => Err(zx::Status::NOT_SUPPORTED),
        }
    }
}

/// A USB lifecycle transition requested through `UsbFunctionInterface`.
#[derive(Debug)]
enum Transition {
    SetConfigured {
        configured: bool,
        responder: fusb_function::UsbFunctionInterfaceSetConfiguredResponder,
    },
    /// `SetInterface` on the data interface, which enables or disables the bulk endpoints.
    SetDataInterface {
        alt_setting: DataAltSetting,
        responder: fusb_function::UsbFunctionInterfaceSetInterfaceResponder,
    },
}

/// Why `ControlActor::interruptible` stopped waiting.
#[derive(Debug)]
enum Interrupt {
    /// The driver scope was cancelled.
    Stop,
    /// `UsbFunctionInterface` returned a stream error and its stream was dropped.
    IfaceClosed,
    /// A transition arrived. It supersedes the transition that was waiting, if any.
    Transition(Transition),
}

/// Why a transition ended without completing.
enum Abort {
    Failed(zx::Status),
    Interrupted(Interrupt),
}

impl From<zx::Status> for Abort {
    fn from(status: zx::Status) -> Self {
        Self::Failed(status)
    }
}

impl From<Interrupt> for Abort {
    fn from(interrupt: Interrupt) -> Self {
        Self::Interrupted(interrupt)
    }
}

pub(crate) struct ControlActorArgs {
    pub(crate) state: Arc<UsbNcmState>,
    pub(crate) comm_intf: InterfaceNumber,
    pub(crate) data_intf: InterfaceNumber,
    pub(crate) int_ep_addr: EndpointAddress,
    pub(crate) function: fusb_function::UsbFunctionProxy,
    pub(crate) iface_stream: fusb_function::UsbFunctionInterfaceRequestStream,
    pub(crate) int_ep_proxy: fusb_endpoint::EndpointProxy,
    pub(crate) int_ep: IntInEndpoint,
}

/// Spawns the single-task USB control actor on `guard`'s scope.
///
/// The actor keeps `guard` until USB teardown completes: `Scope::cancel` (from `Driver::stop`)
/// signals it to stop serving requests and then waits for `CancelAll`, `DisableEndpoint`,
/// `UnregisterVmos`, and `Deconfigure` to finish. Teardown has to run while
/// `UsbFunctionInterface` is still open because `usb-peripheral` rejects `DisableEndpoint` with
/// `BAD_STATE` once the interface closes.
pub(crate) fn spawn(args: ControlActorArgs, guard: ScopeActiveGuard) {
    let scope = guard.to_handle();
    let int_events = args.int_ep_proxy.take_event_stream().fuse();
    let actor = ControlActor {
        state: args.state,
        comm_intf: args.comm_intf,
        data_intf: args.data_intf,
        int_ep_addr: args.int_ep_addr,
        function: args.function,
        iface_stream: Some(args.iface_stream),
        int_ep_proxy: args.int_ep_proxy,
        int_events,
        int_ep: args.int_ep,
        pending_int_notify: PendingIntNotify::None,
        pending_endpoint_disable: false,
        pending_disconnect_notify: false,
        guard,
        serving: true,
    };
    let _: JoinHandle<()> = scope.spawn(actor.run());
}

/// Single-task actor owning the `UsbFunction` proxy, `UsbFunctionInterface` request stream, and
/// Interrupt IN endpoint state.
///
/// Running control requests, Interrupt IN completions, and driver-stop teardown on one task
/// runs USB lifecycle transitions one at a time without async locks and guarantees
/// `iface_stream` stays open until `deconfigure_function` completes.
///
/// A transition waits on `UsbFunction` and `Endpoint` replies that `usb-peripheral` or the
/// controller may hold until the host or the bus makes progress. Every such wait goes through
/// `interruptible`, so the actor keeps answering `Control` requests and processing Interrupt IN
/// completions, and a newer transition or driver stop interrupts the one in flight, which then
/// replies `ZX_ERR_CANCELED`.
struct ControlActor {
    state: Arc<UsbNcmState>,
    comm_intf: InterfaceNumber,
    data_intf: InterfaceNumber,
    int_ep_addr: EndpointAddress,

    function: fusb_function::UsbFunctionProxy,
    /// `Some` while serving or waiting for EOF; dropped immediately on a stream error so Rust FIDL
    /// closes the underlying channel instead of retaining it (https://fxbug.dev/42153903).
    iface_stream: Option<fusb_function::UsbFunctionInterfaceRequestStream>,
    int_ep_proxy: fusb_endpoint::EndpointProxy,
    int_events: Fuse<fusb_endpoint::EndpointEventStream>,

    int_ep: IntInEndpoint,
    pending_int_notify: PendingIntNotify,
    /// Set when endpoints may be enabled that `link` does not account for, so the next
    /// `SetConfigured(true)` or `SetInterface(Alt 1)` disables them before configuring. That is
    /// the case after `DisableEndpoint` returns an unexpected error during `SetConfigured`
    /// teardown or Alt 1 rollback, and after a transition is interrupted: the calls it was waiting
    /// on were already sent and may still take effect.
    ///
    /// While `link.is_configured()`, the Interrupt IN endpoint is already cleanly configured, so
    /// this flag covers only the bulk endpoints and is cleared once both are disabled.
    pending_endpoint_disable: bool,
    /// Set when an online data-interface transition dropped `link` from `OnlineAlt1` to
    /// `ConfiguredAlt0` and has not yet emitted `NETWORK_CONNECTION(0)` or returned to
    /// `OnlineAlt1`. Preserved across interrupted transitions so a failing superseding Alt 0 or
    /// Alt 1 still notifies the host that the link went offline.
    pending_disconnect_notify: bool,

    /// Keeps the driver scope, cancelled by `Driver::stop`, from finishing before `teardown`.
    guard: ScopeActiveGuard,
    /// Cleared when the scope is cancelled. From then on waits still process Interrupt IN
    /// completions but neither read `iface_stream` nor can be interrupted, which `teardown`
    /// relies on.
    serving: bool,
}

impl ControlActor {
    fn bulk_endpoints(&self) -> [EndpointAddress; 2] {
        [self.state.bulk_out_ep_addr, self.state.bulk_in_ep_addr]
    }

    fn all_endpoints(&self) -> [EndpointAddress; 3] {
        [self.int_ep_addr, self.state.bulk_out_ep_addr, self.state.bulk_in_ep_addr]
    }

    fn reset_configuration_defaults(&mut self) {
        self.state.lock_io().reset_configuration_defaults(self.state.ntb_in_max_size);
        self.pending_int_notify = PendingIntNotify::None;
        self.pending_disconnect_notify = false;
    }

    fn reset_data_interface(&mut self) {
        self.state.lock_io().reset_data_interface();
        self.pending_int_notify = PendingIntNotify::None;
    }

    fn handle_control(
        &mut self,
        setup: &fusb_descriptor::UsbSetup,
        write: &[u8],
    ) -> Result<ControlReply, zx::Status> {
        let mut io = self.state.lock_io();
        let &fusb_descriptor::UsbSetup { bm_request_type, b_request, w_value, w_index, w_length } =
            setup;
        let request_type = SetupRequestType::from_raw(bm_request_type);

        if request_type != USB_TYPE_CLASS_INTERFACE_IN
            && request_type != USB_TYPE_CLASS_INTERFACE_OUT
        {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        if u8::try_from(w_index).map(InterfaceNumber::new) != Ok(self.comm_intf) {
            return Err(zx::Status::NOT_SUPPORTED);
        }

        let request = CdcRequest::from_repr(b_request).ok_or(zx::Status::NOT_SUPPORTED)?;
        if request_type == USB_TYPE_CLASS_INTERFACE_IN && !write.is_empty() {
            return Err(zx::Status::INVALID_ARGS);
        }
        match (request_type, request) {
            (USB_TYPE_CLASS_INTERFACE_IN, CdcRequest::GetNtbParameters) => {
                let params =
                    NcmParameters::new(self.state.ntb_in_max_size, self.state.ntb_out_max_size);
                // CDC NCM 1.0 Section 6.2.1: `wValue` must be 0 and `wLength` must be at least 28.
                if w_value != 0 || usize::from(w_length) < size_of_val(&params) {
                    return Err(zx::Status::INVALID_ARGS);
                }
                Ok(ControlReply::NtbParameters(params))
            }
            (USB_TYPE_CLASS_INTERFACE_IN, CdcRequest::GetNtbFormat) => {
                let format = U16::new(NTB_FORMAT_16);
                if w_value != 0 || usize::from(w_length) < size_of_val(&format) {
                    return Err(zx::Status::INVALID_ARGS);
                }
                Ok(ControlReply::NtbFormat(format))
            }
            (USB_TYPE_CLASS_INTERFACE_OUT, CdcRequest::SetNtbFormat) => {
                if io.link.is_online() {
                    return Err(zx::Status::BAD_STATE);
                }
                if w_length != 0 || !write.is_empty() {
                    return Err(zx::Status::INVALID_ARGS);
                }
                if w_value != NTB_FORMAT_16 {
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                Ok(ControlReply::Empty)
            }
            (USB_TYPE_CLASS_INTERFACE_IN, CdcRequest::GetNtbInputSize) => {
                if w_value != 0 || usize::from(w_length) < size_of::<U32>() {
                    return Err(zx::Status::INVALID_ARGS);
                }
                if usize::from(w_length) >= size_of::<NcmNtbInputSize>() {
                    Ok(ControlReply::NtbInputSize(NcmNtbInputSize::new(
                        io.ntb_input_size,
                        io.ntb_in_max_datagrams,
                    )))
                } else {
                    Ok(ControlReply::NtbInputSizeShort(U32::new(io.ntb_input_size.get())))
                }
            }
            (USB_TYPE_CLASS_INTERFACE_OUT, CdcRequest::SetNtbInputSize) => {
                if io.link.is_online() {
                    return Err(zx::Status::BAD_STATE);
                }
                if w_value != 0 || usize::from(w_length) != write.len() {
                    return Err(zx::Status::INVALID_ARGS);
                }
                let (requested_size, max_datagrams) =
                    if let Ok(full) = NcmNtbInputSize::read_from_bytes(write) {
                        (full.ntb_in_max_size(), full.ntb_in_max_datagrams())
                    } else if let Ok(short) = U32::read_from_bytes(write) {
                        (NonZeroU32::new(short.get()), None)
                    } else {
                        return Err(zx::Status::INVALID_ARGS);
                    };
                let Some(requested_size) = requested_size else {
                    return Err(zx::Status::INVALID_ARGS);
                };
                if !(MIN_NTB_INPUT_SIZE..=self.state.ntb_in_max_size).contains(&requested_size) {
                    return Err(zx::Status::INVALID_ARGS);
                }
                io.ntb_input_size = requested_size;
                io.ntb_in_max_datagrams = max_datagrams;
                Ok(ControlReply::Empty)
            }
            (USB_TYPE_CLASS_INTERFACE_OUT, CdcRequest::SetEthernetPacketFilter) => {
                if w_length != 0 || !write.is_empty() {
                    return Err(zx::Status::INVALID_ARGS);
                }
                // Device operates in promiscuous mode; acknowledge host filter requests.
                Ok(ControlReply::Empty)
            }
            _ => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    fn queue_int_requests(&mut self, reqs: &[fusb_request::Request], label: &str) {
        if reqs.is_empty() {
            return;
        }
        match self.int_ep_proxy.queue_requests(reqs) {
            Ok(()) => {}
            Err(err) => {
                warn!("Failed to queue {label} USB requests: {err:?}");
                for vmo_id in reqs.iter().filter_map(endpoint::request_vmo_id) {
                    let _: CompletionKind = self.int_ep.complete(vmo_id);
                }
            }
        }
    }

    /// Processes a batch of Interrupt IN completions, returning completed VMO IDs to `int_ep`.
    ///
    /// Returns `true` if deferred notification draining should be suppressed: either because a
    /// completion reported an expected disconnect/teardown status (`ZX_ERR_IO_NOT_PRESENT` when
    /// the host disconnects, resets the bus, or disables the endpoint; `ZX_ERR_CANCELED`;
    /// `ZX_ERR_PEER_CLOSED`; or `ZX_ERR_BAD_STATE`, which `usb-function-fidl-test` and
    /// `usb-cdc-function` also treat as non-requeuing) or because a completion violated the FIDL
    /// contract by omitting required fields (`status` or request `vmo_id`). Because the USB
    /// peripheral controller flushes queued requests with disconnect statuses before
    /// `UsbFunctionInterface::SetConfigured(false)` arrives, suppressing deferred draining avoids
    /// resubmitting onto a disconnected endpoint or dropping deferred notification state.
    ///
    /// Late completions of quarantined transfers are exempt: their status reports an earlier
    /// teardown, and the slots they free may be the only ones a deferred notification can use.
    fn complete_int_entries(&mut self, completion: Vec<fusb_endpoint::Completion>) -> bool {
        let mut suppress_drain = false;
        for entry in completion {
            let kind = match endpoint::completion_vmo_id(&entry) {
                Some(vmo_id) => self.int_ep.complete(vmo_id),
                None => {
                    error!("Interrupt IN completion missing required request VMO ID: {entry:?}");
                    suppress_drain = true;
                    CompletionKind::Unmatched
                }
            };
            match entry.status.map(zx::Status::ok) {
                Some(Ok(())) => {}
                Some(Err(
                    zx::Status::PEER_CLOSED
                    | zx::Status::CANCELED
                    | zx::Status::IO_NOT_PRESENT
                    | zx::Status::BAD_STATE,
                )) => match kind {
                    CompletionKind::InFlight | CompletionKind::Unmatched => suppress_drain = true,
                    CompletionKind::Late => {}
                },
                Some(Err(status)) => {
                    warn!("Interrupt IN transfer completed with error: {status:?}");
                }
                None => {
                    error!("Interrupt IN completion missing required status field: {entry:?}");
                    suppress_drain = true;
                }
            }
        }
        suppress_drain
    }

    fn handle_int_event(
        &mut self,
        event: Option<Result<fusb_endpoint::EndpointEvent, fidl::Error>>,
    ) {
        let completion = match event {
            Some(Ok(fusb_endpoint::EndpointEvent::OnCompletion { completion })) => completion,
            Some(Err(err)) => {
                warn!("Interrupt IN endpoint event stream error: {err:?}");
                self.int_ep.mark_closed();
                return;
            }
            None => {
                if !self.int_ep.is_closed() {
                    warn!("Interrupt IN endpoint event stream closed");
                    self.int_ep.mark_closed();
                }
                return;
            }
        };

        let suppress_drain = self.complete_int_entries(completion);
        let link = self.state.lock_io().link;
        if !link.is_configured() || suppress_drain {
            return;
        }
        let conn_state = if link.is_online() {
            NetworkConnectionState::Connected
        } else {
            NetworkConnectionState::Disconnected
        };
        self.drain_pending_int_notify(conn_state, "deferred interrupt IN");
    }

    fn drain_pending_int_notify(&mut self, conn_state: NetworkConnectionState, label: &str) {
        let try_next = |this: &mut Self,
                        data: &[u8],
                        next_state: PendingIntNotify,
                        kind: &str|
         -> Option<fusb_request::Request> {
            match this.int_ep.make_request(data) {
                Ok(req) => {
                    this.pending_int_notify = next_state;
                    Some(req)
                }
                Err(MakeRequestError::PoolExhausted) => None,
                Err(MakeRequestError::Closed) => {
                    this.pending_int_notify = PendingIntNotify::None;
                    None
                }
                Err(err @ (MakeRequestError::VmoWrite(_) | MakeRequestError::VmoCacheClean(_))) => {
                    error!("Failed to prepare {kind} Interrupt IN request: {err:?}");
                    this.pending_int_notify = PendingIntNotify::None;
                    None
                }
            }
        };

        let conn_notif = UsbCdcNotification::network_connection(self.comm_intf, conn_state);

        let (first, second) = match self.pending_int_notify {
            PendingIntNotify::None => return,
            // CDC NCM 1.0 Section 7.1: send `CONNECTION_SPEED_CHANGE` before
            // `NETWORK_CONNECTION(1)` when bringing the link online.
            PendingIntNotify::SpeedAndConnection => {
                let speed_notif =
                    UsbCdcSpeedChangeNotification::new(self.comm_intf, NCM_SPEED, NCM_SPEED);
                let Some(speed_req) = try_next(
                    self,
                    speed_notif.as_bytes(),
                    PendingIntNotify::Connection,
                    "speed-change",
                ) else {
                    return;
                };
                let conn_req =
                    try_next(self, conn_notif.as_bytes(), PendingIntNotify::None, "connection");
                (speed_req, conn_req)
            }
            PendingIntNotify::Connection => {
                let Some(conn_req) =
                    try_next(self, conn_notif.as_bytes(), PendingIntNotify::None, "connection")
                else {
                    return;
                };
                (conn_req, None)
            }
        };
        match second {
            Some(second) => self.queue_int_requests(&[first, second], label),
            None => self.queue_int_requests(&[first], label),
        }
    }

    async fn cancel_and_wait_int(&mut self) -> Result<(), Interrupt> {
        if self.int_ep.in_flight_count() == 0 {
            return Ok(());
        }
        let int_ep_proxy = self.int_ep_proxy.clone();
        match self
            .interruptible(endpoint::cancel_endpoint_all(&int_ep_proxy, self.int_ep_addr))
            .await?
        {
            CancelOutcome::Closed => self.int_ep.mark_closed(),
            CancelOutcome::Failed => {
                let quarantined = self.int_ep.quarantine_in_flight();
                if quarantined > 0 {
                    warn!(
                        "Quarantining {quarantined} Interrupt IN transfer(s) after CancelAll \
                         failure"
                    );
                }
            }
            CancelOutcome::Canceled => {
                // `step` returns each time `handle_int_event` has returned completed transfers
                // to `int_ep` or closed it.
                let mut timeout = pin!(Timer::new(CANCEL_IDLE_WAIT_TIMEOUT).fuse());
                while self.int_ep.in_flight_count() > 0 {
                    if self.step(&mut timeout).await?.is_some() {
                        let quarantined = self.int_ep.quarantine_in_flight();
                        warn!(
                            "Timed out waiting for {quarantined} canceled Interrupt IN \
                             transfer(s) to complete; quarantining VMO ID(s)"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_set_configured(&mut self, configured: bool) -> Result<(), Abort> {
        let function = self.function.clone();
        if !configured {
            self.reset_configuration_defaults();
            self.cancel_and_wait_int().await?;
            let res = self
                .interruptible(endpoint::disable_endpoints(&function, self.all_endpoints()))
                .await?;
            self.pending_endpoint_disable = res.is_err();
            return res.map_err(Abort::Failed);
        }

        let prev_link = {
            let mut io = self.state.lock_io();
            let prev_link = io.link;
            io.reset_configuration_defaults(self.state.ntb_in_max_size);
            prev_link
        };
        self.pending_int_notify = PendingIntNotify::None;
        self.pending_disconnect_notify = false;
        // Even though `usb-peripheral` normally sends `SetConfigured(false)` before
        // `SetConfigured(true)`, active or stale endpoints still need teardown here for two
        // reasons: (1) if an earlier `SetConfigured(false)` failed `DisableEndpoint`,
        // `usb-peripheral` marks the function unconfigured and sends `SetConfigured(true)` on
        // retry (`pending_endpoint_disable`); and (2) `UsbFunctionInterface.SetConfigured` permits
        // repeated `SetConfigured(true)` soft resets (USB 2.0 §9.4.7, exercised by
        // `usb-function-fidl-test`). Cancel and disable before reconfiguring so `DATA0` toggles
        // reset cleanly.
        match prev_link {
            UsbLinkState::Unconfigured if !self.pending_endpoint_disable => {}
            UsbLinkState::ConfiguredAlt0 if !self.pending_endpoint_disable => {
                self.cancel_and_wait_int().await?;
                let res = self
                    .interruptible(endpoint::disable_endpoint(&function, self.int_ep_addr))
                    .await?;
                self.pending_endpoint_disable = res.is_err();
                res?;
            }
            UsbLinkState::Unconfigured
            | UsbLinkState::ConfiguredAlt0
            | UsbLinkState::OnlineAlt1 => {
                self.cancel_and_wait_int().await?;
                let res = self
                    .interruptible(endpoint::disable_endpoints(&function, self.all_endpoints()))
                    .await?;
                self.pending_endpoint_disable = res.is_err();
                res?;
            }
        }
        if self.int_ep.is_closed() {
            return Err(zx::Status::PEER_CLOSED.into());
        }
        let int_cfg = int_endpoint_config();
        self.interruptible(endpoint::configure_endpoint(&function, self.int_ep_addr, &int_cfg))
            .await??;
        self.state.lock_io().link = UsbLinkState::ConfiguredAlt0;
        Ok(())
    }

    fn notify_pending_disconnect(&mut self) {
        if std::mem::take(&mut self.pending_disconnect_notify) {
            assert!(!self.state.lock_io().link.is_online());
            self.pending_int_notify = PendingIntNotify::Connection;
            self.drain_pending_int_notify(NetworkConnectionState::Disconnected, "interrupt IN");
        }
    }

    async fn handle_set_interface_alt0(&mut self) -> Result<(), Abort> {
        let function = self.function.clone();
        match self
            .interruptible(endpoint::disable_endpoints(&function, self.bulk_endpoints()))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(status)) => {
                self.notify_pending_disconnect();
                return Err(status.into());
            }
            Err(interrupt) => return Err(interrupt.into()),
        }
        self.pending_endpoint_disable = false;
        self.pending_disconnect_notify = false;
        self.reset_data_interface();
        self.pending_int_notify = PendingIntNotify::Connection;
        self.drain_pending_int_notify(NetworkConnectionState::Disconnected, "interrupt IN");
        Ok(())
    }

    async fn handle_set_interface_alt1(&mut self) -> Result<(), Abort> {
        let function = self.function.clone();
        let was_online = self.state.lock_io().link.is_online() || self.pending_disconnect_notify;
        if was_online || self.pending_endpoint_disable {
            match self
                .interruptible(endpoint::disable_endpoints(&function, self.bulk_endpoints()))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(status)) => {
                    self.notify_pending_disconnect();
                    return Err(status.into());
                }
                Err(interrupt) => return Err(interrupt.into()),
            }
            self.pending_endpoint_disable = false;
        }
        if was_online {
            self.reset_data_interface();
            self.pending_disconnect_notify = true;
        }

        let bulk_cfg = bulk_endpoint_config();
        let bulk_out_ep_addr = self.state.bulk_out_ep_addr;
        let bulk_in_ep_addr = self.state.bulk_in_ep_addr;
        let configure_res: Result<(), Abort> = async {
            self.interruptible(endpoint::configure_endpoint(
                &function,
                bulk_out_ep_addr,
                &bulk_cfg,
            ))
            .await??;
            if let Err(status) = self
                .interruptible(endpoint::configure_endpoint(&function, bulk_in_ep_addr, &bulk_cfg))
                .await?
            {
                if let Err(rollback_err) = self
                    .interruptible(endpoint::disable_endpoint(&function, bulk_out_ep_addr))
                    .await?
                {
                    self.pending_endpoint_disable = true;
                    warn!(
                        "Failed to roll back bulk OUT endpoint after bulk IN configure error: \
                         {rollback_err:?}"
                    );
                }
                return Err(status.into());
            }
            Ok(())
        }
        .await;
        if let Err(abort) = configure_res {
            // Skip the disconnect notification when interrupted: `pending_disconnect_notify` stays
            // armed so a failing superseding Alt 0/Alt 1 still emits it, while a stop or
            // `SetConfigured` clears it.
            if matches!(abort, Abort::Failed(_)) {
                self.notify_pending_disconnect();
            }
            return Err(abort);
        }

        self.state.lock_io().link = UsbLinkState::OnlineAlt1;
        self.pending_disconnect_notify = false;
        self.pending_int_notify = PendingIntNotify::SpeedAndConnection;
        self.drain_pending_int_notify(NetworkConnectionState::Connected, "interrupt IN");
        Ok(())
    }

    /// Validates a `SetInterface` request against the current link state, returning `Some` for a
    /// data-interface transition and `None` for the communication interface (which needs no
    /// transition).
    fn check_set_interface(
        &self,
        interface: InterfaceNumber,
        alt_setting: AlternateSetting,
    ) -> Result<Option<DataAltSetting>, zx::Status> {
        let configured = self.state.lock_io().link.is_configured();

        if interface == self.comm_intf {
            if alt_setting != AlternateSetting::DEFAULT {
                return Err(zx::Status::NOT_SUPPORTED);
            }
            if !configured {
                return Err(zx::Status::BAD_STATE);
            }
            return Ok(None);
        }

        if interface != self.data_intf {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        let data_alt = DataAltSetting::try_from(alt_setting)?;
        if !configured {
            return Err(zx::Status::BAD_STATE);
        }
        Ok(Some(data_alt))
    }

    /// Replies to `req` unless it starts a lifecycle transition, which is returned instead.
    fn handle_iface_request(
        &mut self,
        req: fusb_function::UsbFunctionInterfaceRequest,
    ) -> Option<Transition> {
        match req {
            fusb_function::UsbFunctionInterfaceRequest::Control { setup, write, responder } => {
                let res = self.handle_control(&setup, &write);
                let send_res = match res {
                    Ok(reply) => responder.send(Ok(reply.as_bytes())),
                    Err(status) => responder.send(Err(status.into_raw())),
                };
                if let Err(err) = send_res {
                    warn!("Failed to send UsbFunctionInterface::Control reply: {err:?}");
                }
                None
            }
            fusb_function::UsbFunctionInterfaceRequest::SetConfigured {
                configured,
                // TODO(https://fxbug.dev/550482896): Record the negotiated USB speed and report
                // matching bitrates in `CONNECTION_SPEED_CHANGE` once per-speed descriptors are
                // supported.
                speed: _,
                responder,
            } => Some(Transition::SetConfigured { configured, responder }),
            fusb_function::UsbFunctionInterfaceRequest::SetInterface {
                interface,
                alt_setting,
                responder,
            } => {
                let interface = InterfaceNumber::new(interface);
                let alt_setting = AlternateSetting::new(alt_setting);
                let reply = match self.check_set_interface(interface, alt_setting) {
                    Ok(Some(alt_setting)) => {
                        return Some(Transition::SetDataInterface { alt_setting, responder });
                    }
                    Ok(None) => Ok(()),
                    Err(status) => Err(status.into_raw()),
                };
                if let Err(err) = responder.send(reply) {
                    warn!("Failed to send UsbFunctionInterface::SetInterface reply: {err:?}");
                }
                None
            }
            fusb_function::UsbFunctionInterfaceRequest::_UnknownMethod { ordinal, .. } => {
                warn!("Ignoring unknown UsbFunctionInterface method ordinal {ordinal:#x}");
                None
            }
        }
    }

    /// Runs `transition` and replies to its request. Returns the interrupt that cut it short, if
    /// any, in which case the reply is `ZX_ERR_CANCELED`.
    async fn run_transition(&mut self, transition: Transition) -> Option<Interrupt> {
        let res = match &transition {
            Transition::SetConfigured { configured, .. } => {
                self.handle_set_configured(*configured).await
            }
            Transition::SetDataInterface { alt_setting, .. } => match *alt_setting {
                DataAltSetting::Alt0 => self.handle_set_interface_alt0().await,
                DataAltSetting::Alt1 => self.handle_set_interface_alt1().await,
            },
        };
        let (reply, interrupt) = match res {
            Ok(()) => (Ok(()), None),
            Err(Abort::Failed(status)) => (Err(status.into_raw()), None),
            Err(Abort::Interrupted(interrupt)) => {
                self.pending_endpoint_disable = true;
                (Err(zx::Status::CANCELED.into_raw()), Some(interrupt))
            }
        };
        if !matches!(interrupt, Some(Interrupt::IfaceClosed)) {
            let send_res = match transition {
                Transition::SetConfigured { responder, .. } => responder.send(reply),
                Transition::SetDataInterface { responder, .. } => responder.send(reply),
            };
            if let Err(err) = send_res {
                warn!("Failed to send UsbFunctionInterface transition reply: {err:?}");
            }
        }
        interrupt
    }

    /// Awaits `fut`, typically a `UsbFunction` or `Endpoint` reply, while answering `Control`
    /// requests and processing Interrupt IN completions. Returns `Err` without waiting for `fut`
    /// if the driver scope is cancelled or a transition arrives.
    async fn interruptible<T>(&mut self, fut: impl Future<Output = T>) -> Result<T, Interrupt> {
        let mut fut = pin!(fut.fuse());
        loop {
            if let Some(output) = self.step(&mut fut).await? {
                return Ok(output);
            }
        }
    }

    /// Waits for whichever comes first and returns `Ok(Some(_))` once `fut` completes,
    /// `Ok(None)` after handling an Interrupt IN completion or a request that starts no
    /// transition, and `Err` if the wait is interrupted.
    async fn step<T>(
        &mut self,
        mut fut: &mut (impl FusedFuture<Output = T> + Unpin),
    ) -> Result<Option<T>, Interrupt> {
        enum Event<T> {
            Done(T),
            Stop,
            Int(Option<Result<fusb_endpoint::EndpointEvent, fidl::Error>>),
            Iface(Option<Result<fusb_function::UsbFunctionInterfaceRequest, fidl::Error>>),
        }

        let int_events = &mut self.int_events;
        let event = if self.serving {
            let mut cancelled = pin!(self.guard.on_cancel().fuse());
            // Keep draining Interrupt IN completions until the scope is cancelled even after
            // `iface_stream` terminates or is dropped.
            if let Some(iface_stream) = self.iface_stream.as_mut() {
                let mut next_req = pin!(iface_stream.next().fuse());
                futures::select_biased! {
                    () = cancelled => Event::Stop,
                    event = int_events.next() => Event::Int(event),
                    output = fut => Event::Done(output),
                    req = next_req => Event::Iface(req),
                }
            } else {
                futures::select_biased! {
                    () = cancelled => Event::Stop,
                    event = int_events.next() => Event::Int(event),
                    output = fut => Event::Done(output),
                }
            }
        } else {
            futures::select_biased! {
                event = int_events.next() => Event::Int(event),
                output = fut => Event::Done(output),
            }
        };
        match event {
            Event::Done(output) => return Ok(Some(output)),
            Event::Stop => {
                self.serving = false;
                return Err(Interrupt::Stop);
            }
            Event::Int(event) => self.handle_int_event(event),
            Event::Iface(Some(Ok(req))) => {
                if let Some(transition) = self.handle_iface_request(req) {
                    return Err(Interrupt::Transition(transition));
                }
            }
            Event::Iface(Some(Err(err))) => {
                warn!("UsbFunctionInterface request stream error: {err:?}");
                // Drop the stream so Rust FIDL closes the underlying channel
                // (https://fxbug.dev/42153903), and interrupt any in-flight transition so its
                // responder releases its `Arc<ServeInner>`.
                self.iface_stream = None;
                return Err(Interrupt::IfaceClosed);
            }
            Event::Iface(None) => {
                self.iface_stream = None;
            }
        }
        Ok(None)
    }

    /// Serves `Control` requests and Interrupt IN completions until a transition or driver stop
    /// arrives.
    async fn next_interrupt(&mut self) -> Interrupt {
        match self.interruptible(std::future::pending::<Infallible>()).await {
            Ok(never) => match never {},
            Err(interrupt) => interrupt,
        }
    }

    async fn teardown(&mut self) {
        self.reset_configuration_defaults();
        // Cancel and drain in-flight Interrupt IN requests, disable endpoints, unregister idle
        // VMOs, and deconfigure the USB function while `self.iface_stream` is still open so
        // `usb-peripheral` teardown does not race in-flight `cancel_all()` calls.
        self.cancel_and_wait_int().await.expect("interrupted while not serving");
        if let Err(status) = endpoint::disable_endpoints(&self.function, self.all_endpoints()).await
        {
            warn!("Continuing teardown after endpoint disable failure: {status:?}");
        }
        self.int_ep.unregister_free(&self.int_ep_proxy, self.int_ep_addr).await;
        deconfigure_function(&self.function).await;
    }

    /// Runs transitions until the driver scope is cancelled, then tears down USB state.
    /// `self.guard` is released on return, which lets the scope finish cancelling.
    async fn run(mut self) {
        let mut interrupt = self.next_interrupt().await;
        loop {
            interrupt = match interrupt {
                Interrupt::Stop => break,
                Interrupt::IfaceClosed => self.next_interrupt().await,
                Interrupt::Transition(transition) => match self.run_transition(transition).await {
                    Some(interrupt) => interrupt,
                    None => self.next_interrupt().await,
                },
            };
        }
        self.teardown().await;
    }
}

async fn deconfigure_function(func: &fusb_function::UsbFunctionProxy) {
    match func.deconfigure().await.map(|res| res.map_err(zx::Status::err_from_raw)) {
        Ok(Ok(()))
        | Ok(Err(zx::Status::PEER_CLOSED | zx::Status::CANCELED | zx::Status::IO_NOT_PRESENT)) => {}
        Ok(Err(status)) => {
            warn!("deconfigure failed: {status:?}");
        }
        Err(err) if err.is_closed() => {}
        Err(err) => {
            warn!("FIDL error in deconfigure: {err:?}");
        }
    }
}
