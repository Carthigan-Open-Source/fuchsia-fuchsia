// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_next::Responder;
use fidl_next_fuchsia_wlan_common as wlan_common;
use fidl_next_fuchsia_wlan_phy as phy;
use wlan_trace as wtrace;
use zx::Status;

/// Logs a message prefaced by a connection identifier.
macro_rules! conn_log {
    ($level:ident, $conn_id:expr, $msg:literal $(, $args:expr)* $(,)?) => {{
        log::$level!(concat!("[conn {}] ", $msg), $conn_id $(, $args)*);
    }}
}

/// Logs a WARNING-level message indicating the response to a request failed.
macro_rules! conn_log_respond_error {
    ($conn_id:expr, $method_name:expr, $error_msg:expr) => {{
        conn_log!(warn, $conn_id, "Failed to respond to {} call: {}", $method_name, $error_msg);
    }};
}

/// Records a trace duration and logs a TRACE-level message indicating that the method was called.
macro_rules! conn_log_method_call {
    ($conn_id:expr, $method_name:expr) => {{
        wtrace::duration!($method_name);
        conn_log!(trace, $conn_id, "{} called", $method_name);
    }};
}

pub(crate) struct PhyService {
    pub(crate) scope: fuchsia_async::ScopeHandle,
    pub(crate) next_conn_id: std::sync::atomic::AtomicU32,
}

impl phy::ServiceHandler for PhyService {
    fn device(&self, server_end: fidl_next::ServerEnd<phy::WlanPhy>) {
        let conn_id = self.next_conn_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        log::trace!("[conn {}] connector called with server_end: {:?}", conn_id, server_end);
        self.scope.spawn_local(async move {
            log::trace!("[conn {}] task started", conn_id);
            let dispatcher = fidl_next::ServerDispatcher::new(server_end);
            match dispatcher.run_local(WlanPhyServer { conn_id }).await {
                Ok(_) => log::trace!("[conn {}] task finished successfully", conn_id),
                Err(e) => log::error!("[conn {}] task finished with error: {:?}", conn_id, e),
            }
        });
    }
}

pub(crate) struct WlanPhyServer {
    pub(crate) conn_id: u32,
}

impl phy::WlanPhyLocalServerHandler for WlanPhyServer {
    async fn init(
        &mut self,
        _request: fidl_next::Request<phy::wlan_phy::Init>,
        responder: Responder<phy::wlan_phy::Init>,
    ) {
        conn_log_method_call!(self.conn_id, "init");
        let response = phy::WlanPhyInitResponse::default();
        if let Err(e) = responder.respond(response).await {
            conn_log_respond_error!(self.conn_id, "init", e);
        }
    }

    async fn get_supported_mac_roles(
        &mut self,
        responder: Responder<phy::wlan_phy::GetSupportedMacRoles>,
    ) {
        conn_log_method_call!(self.conn_id, "get_supported_mac_roles");
        let roles = vec![wlan_common::WlanMacRole::Client];
        let response = phy::WlanPhyGetSupportedMacRolesResponse {
            supported_mac_roles: Some(roles),
            ..Default::default()
        };
        if let Err(e) = responder.respond(response).await {
            conn_log_respond_error!(self.conn_id, "get_supported_mac_roles", e);
        }
    }

    async fn create_iface(
        &mut self,
        _request: fidl_next::Request<phy::wlan_phy::CreateIface>,
        responder: Responder<phy::wlan_phy::CreateIface>,
    ) {
        conn_log_method_call!(self.conn_id, "create_iface");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "create_iface", e);
        }
    }

    async fn destroy_iface(
        &mut self,
        _request: fidl_next::Request<phy::wlan_phy::DestroyIface>,
        responder: Responder<phy::wlan_phy::DestroyIface>,
    ) {
        conn_log_method_call!(self.conn_id, "destroy_iface");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "destroy_iface", e);
        }
    }

    async fn set_country(
        &mut self,
        _request: fidl_next::Request<phy::wlan_phy::SetCountry>,
        responder: Responder<phy::wlan_phy::SetCountry>,
    ) {
        conn_log_method_call!(self.conn_id, "set_country");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "set_country", e);
        }
    }

    async fn clear_country(&mut self, responder: Responder<phy::wlan_phy::ClearCountry>) {
        conn_log_method_call!(self.conn_id, "clear_country");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "clear_country", e);
        }
    }

    async fn get_country(&mut self, responder: Responder<phy::wlan_phy::GetCountry>) {
        conn_log_method_call!(self.conn_id, "get_country");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "get_country", e);
        }
    }

    async fn set_power_save_mode(
        &mut self,
        _request: fidl_next::Request<phy::wlan_phy::SetPowerSaveMode>,
        responder: Responder<phy::wlan_phy::SetPowerSaveMode>,
    ) {
        conn_log_method_call!(self.conn_id, "set_power_save_mode");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "set_power_save_mode", e);
        }
    }

    async fn get_power_save_mode(&mut self, responder: Responder<phy::wlan_phy::GetPowerSaveMode>) {
        conn_log_method_call!(self.conn_id, "get_power_save_mode");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "get_power_save_mode", e);
        }
    }

    async fn reset(&mut self, responder: Responder<phy::wlan_phy::Reset>) {
        conn_log_method_call!(self.conn_id, "reset");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "reset", e);
        }
    }

    async fn get_power_state(&mut self, responder: Responder<phy::wlan_phy::GetPowerState>) {
        conn_log_method_call!(self.conn_id, "get_power_state");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "get_power_state", e);
        }
    }

    async fn set_bt_coexistence_mode(
        &mut self,
        _request: fidl_next::Request<phy::wlan_phy::SetBtCoexistenceMode>,
        responder: Responder<phy::wlan_phy::SetBtCoexistenceMode>,
    ) {
        conn_log_method_call!(self.conn_id, "set_bt_coexistence_mode");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "set_bt_coexistence_mode", e);
        }
    }

    async fn set_tx_power_scenario(
        &mut self,
        _request: fidl_next::Request<phy::wlan_phy::SetTxPowerScenario>,
        responder: Responder<phy::wlan_phy::SetTxPowerScenario>,
    ) {
        conn_log_method_call!(self.conn_id, "set_tx_power_scenario");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "set_tx_power_scenario", e);
        }
    }

    async fn reset_tx_power_scenario(
        &mut self,
        responder: Responder<phy::wlan_phy::ResetTxPowerScenario>,
    ) {
        conn_log_method_call!(self.conn_id, "reset_tx_power_scenario");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "reset_tx_power_scenario", e);
        }
    }

    async fn get_tx_power_scenario(
        &mut self,
        responder: Responder<phy::wlan_phy::GetTxPowerScenario>,
    ) {
        conn_log_method_call!(self.conn_id, "get_tx_power_scenario");
        if let Err(e) = responder.respond_err(Status::NOT_SUPPORTED).await {
            conn_log_respond_error!(self.conn_id, "get_tx_power_scenario", e);
        }
    }
}
