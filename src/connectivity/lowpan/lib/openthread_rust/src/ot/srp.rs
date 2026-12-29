// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// for now, we allow this for this module because we can't apply it
// specifically to the type `ChangedFlags`, due to a bug in `bitflags!`.
#![allow(missing_docs)]

use crate::ot::DnsTxtEntryIterator;
use crate::prelude_internal::*;

/// Represents the SRP server state.
///
/// Functional equivalent of [`otsys::otSrpServerState`](crate::otsys::otSrpServerState).
#[derive(Debug, Copy, Clone, Eq, Ord, PartialOrd, PartialEq, num_derive::FromPrimitive)]
#[allow(missing_docs)]
pub enum SrpServerState {
    /// Functional equivalent of
    /// [`otsys::otSrpServerState_OT_SRP_SERVER_STATE_DISABLED`](crate::otsys::otSrpServerState_OT_SRP_SERVER_STATE_DISABLED).
    Disabled = OT_SRP_SERVER_STATE_DISABLED as isize,

    /// Functional equivalent of
    /// [`otsys::otSrpServerState_OT_SRP_SERVER_STATE_RUNNING`](crate::otsys::otSrpServerState_OT_SRP_SERVER_STATE_RUNNING).
    Running = OT_SRP_SERVER_STATE_RUNNING as isize,

    /// Functional equivalent of
    /// [`otsys::otSrpServerState_OT_SRP_SERVER_STATE_STOPPED`](crate::otsys::otSrpServerState_OT_SRP_SERVER_STATE_STOPPED).
    Stopped = OT_SRP_SERVER_STATE_STOPPED as isize,
}

/// Represents the SRP server address mode.
///
/// Functional equivalent of
/// [`otsys::otSrpServerAddressMode`](crate::otsys::otSrpServerAddressMode).
#[derive(Debug, Copy, Clone, Eq, Ord, PartialOrd, PartialEq, num_derive::FromPrimitive)]
#[allow(missing_docs)]
pub enum SrpServerAddressMode {
    /// Functional equivalent of
    /// [`otsys::otSrpServerAddressMode_OT_SRP_SERVER_ADDRESS_MODE_UNICAST`](crate::otsys::otSrpServerAddressMode_OT_SRP_SERVER_ADDRESS_MODE_UNICAST).
    Unicast = OT_SRP_SERVER_ADDRESS_MODE_UNICAST as isize,

    /// Functional equivalent of
    /// [`otsys::otSrpServerAddressMode_OT_SRP_SERVER_ADDRESS_MODE_ANYCAST`](crate::otsys::otSrpServerAddressMode_OT_SRP_SERVER_ADDRESS_MODE_ANYCAST).
    Anycast = OT_SRP_SERVER_ADDRESS_MODE_ANYCAST as isize,
}

/// Iterates over the available SRP server hosts. See [`SrpServer::srp_server_get_hosts`].
pub struct SrpServerHostIterator<'a, T: SrpServer> {
    prev: Option<&'a SrpServerHost>,
    ot_instance: &'a T,
}

// This cannot be easily derived because T doesn't implement `Clone`,
// so we must implement it manually.
impl<T: SrpServer> Clone for SrpServerHostIterator<'_, T> {
    fn clone(&self) -> Self {
        SrpServerHostIterator { prev: self.prev, ot_instance: self.ot_instance }
    }
}

impl<T: SrpServer> std::fmt::Debug for SrpServerHostIterator<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[")?;
        for item in self.clone() {
            item.fmt(f)?;
            write!(f, ",")?;
        }
        write!(f, "]")
    }
}

impl<'a, T: SrpServer> Iterator for SrpServerHostIterator<'a, T> {
    type Item = &'a SrpServerHost;

    fn next(&mut self) -> Option<Self::Item> {
        self.prev = self.ot_instance.srp_server_next_host(self.prev);
        self.prev
    }
}

/// Iterates over all the available SRP services.
#[derive(Clone)]
pub struct SrpServerServiceIterator<'a> {
    prev: Option<&'a SrpServerService>,
    host: &'a SrpServerHost,
}

impl std::fmt::Debug for SrpServerServiceIterator<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[")?;
        for item in self.clone() {
            item.fmt(f)?;
            write!(f, ",")?;
        }
        write!(f, "]")
    }
}

impl<'a> Iterator for SrpServerServiceIterator<'a> {
    type Item = &'a SrpServerService;

    fn next(&mut self) -> Option<Self::Item> {
        self.prev = self.host.next_service(self.prev);
        self.prev
    }
}

/// This opaque type (only used by reference) represents a SRP host.
///
/// Functional equivalent of [`otsys::otSrpServerHost`](crate::otsys::otSrpServerHost).
#[repr(transparent)]
pub struct SrpServerHost(otSrpServerHost);
impl_ot_castable!(opaque SrpServerHost, otSrpServerHost);

impl std::fmt::Debug for SrpServerHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("otSrpServerHost")
            .field("full_name", &self.full_name_cstr())
            .field("addresses", &self.addresses())
            .field("is_deleted", &self.is_deleted())
            .field("services", &self.services())
            .finish()
    }
}

impl SrpServerHost {
    /// Functional equivalent of
    /// [`otsys::otSrpServerHostGetAddresses`](crate::otsys::otSrpServerHostGetAddresses).
    pub fn addresses(&self) -> &[Ip6Address] {
        let mut addresses_len = 0u8;
        unsafe {
            let addresses_ptr =
                otSrpServerHostGetAddresses(self.as_ot_ptr(), &mut addresses_len as *mut u8);

            if addresses_ptr.is_null() || addresses_len == 0 {
                return &[];
            }

            std::slice::from_raw_parts(addresses_ptr as *const Ip6Address, addresses_len as usize)
        }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerHostMatchesFullName`](crate::otsys::otSrpServerHostMatchesFullName).
    pub fn matches_full_name_cstr(&self, full_name: &CStr) -> bool {
        unsafe { otSrpServerHostMatchesFullName(self.as_ot_ptr(), full_name.as_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerHostGetFullName`](crate::otsys::otSrpServerHostGetFullName).
    pub fn full_name_cstr(&self) -> &CStr {
        unsafe { CStr::from_ptr(otSrpServerHostGetFullName(self.as_ot_ptr())) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerHostIsDeleted`](crate::otsys::otSrpServerHostIsDeleted).
    pub fn is_deleted(&self) -> bool {
        unsafe { otSrpServerHostIsDeleted(self.as_ot_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerHostGetLeaseInfo`](crate::otsys::otSrpServerHostGetLeaseInfo).
    pub fn get_lease_info(&self, lease_info: &mut SrpServerLeaseInfo) {
        unsafe { otSrpServerHostGetLeaseInfo(self.as_ot_ptr(), lease_info.as_ot_mut_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerHostGetNextService`](crate::otsys::otSrpServerHostGetNextService).
    pub fn next_service<'a>(
        &'a self,
        prev: Option<&'a SrpServerService>,
    ) -> Option<&'a SrpServerService> {
        let prev = prev.map(|x| x.as_ot_ptr()).unwrap_or(null());
        unsafe {
            SrpServerService::ref_from_ot_ptr(otSrpServerHostGetNextService(self.as_ot_ptr(), prev))
        }
    }

    /// Returns an iterator over all of the services for this host.
    pub fn services(&self) -> SrpServerServiceIterator<'_> {
        SrpServerServiceIterator { prev: None, host: self }
    }
}

/// Iterates over all the available SRP services subtypes.
#[derive(Clone)]
pub struct SrpServerServiceSubtypeIterator<'a> {
    service: &'a SrpServerService,
    next_i: u16,
}

impl std::fmt::Debug for SrpServerServiceSubtypeIterator<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[")?;
        for item in self.clone() {
            item.fmt(f)?;
            write!(f, ",")?;
        }
        write!(f, "]")
    }
}

impl<'a> Iterator for SrpServerServiceSubtypeIterator<'a> {
    type Item = &'a CStr;

    fn next(&mut self) -> Option<Self::Item> {
        let ret = self.service.subtype_service_name_at(self.next_i);
        if ret.is_some() {
            self.next_i += 1;
        }
        ret
    }
}

/// This opaque type (only used by reference) represents a SRP service.
///
/// Functional equivalent of [`otsys::otSrpServerService`](crate::otsys::otSrpServerService).
#[repr(transparent)]
pub struct SrpServerService(otSrpServerService);
impl_ot_castable!(opaque SrpServerService, otSrpServerService);

impl std::fmt::Debug for SrpServerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_deleted() {
            f.debug_struct("otSrpServerService")
                .field("service_name", &self.service_name_cstr())
                .field("instance_name", &self.instance_name_cstr())
                .field("is_deleted", &self.is_deleted())
                .finish()
        } else {
            f.debug_struct("otSrpServerService")
                .field("service_name", &self.service_name_cstr())
                .field("instance_name", &self.instance_name_cstr())
                .field("is_deleted", &self.is_deleted())
                .field("txt_data", &ascii_dump(self.txt_data()))
                .field("txt_entries", &self.txt_entries().collect::<Vec<_>>())
                .field("port", &self.port())
                .field("priority", &self.priority())
                .field("weight", &self.weight())
                .field("subtypes", &self.subtypes())
                .field("ttl", &self.ttl())
                .finish()
        }
    }
}

impl SrpServerService {
    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetPort`](crate::otsys::otSrpServerServiceGetPort).
    pub fn port(&self) -> u16 {
        unsafe { otSrpServerServiceGetPort(self.as_ot_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetPriority`](crate::otsys::otSrpServerServiceGetPriority).
    pub fn priority(&self) -> u16 {
        unsafe { otSrpServerServiceGetPriority(self.as_ot_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceIsDeleted`](crate::otsys::otSrpServerServiceIsDeleted).
    pub fn is_deleted(&self) -> bool {
        unsafe { otSrpServerServiceIsDeleted(self.as_ot_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetLeaseInfo`](crate::otsys::otSrpServerServiceGetLeaseInfo).
    pub fn get_lease_info(&self, lease_info: &mut SrpServerLeaseInfo) {
        unsafe { otSrpServerServiceGetLeaseInfo(self.as_ot_ptr(), lease_info.as_ot_mut_ptr()) }
    }

    /// Returns an iterator over all of the subtypes.
    pub fn subtypes(&self) -> SrpServerServiceSubtypeIterator<'_> {
        SrpServerServiceSubtypeIterator { service: self, next_i: 0 }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetNumberOfSubTypes`](crate::otsys::otSrpServerServiceGetNumberOfSubTypes).
    pub fn number_of_subtypes(&self) -> u16 {
        unsafe { otSrpServerServiceGetNumberOfSubTypes(self.as_ot_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetSubTypeServiceNameAt`](crate::otsys::otSrpServerServiceGetSubTypeServiceNameAt).
    pub fn subtype_service_name_at(&self, i: u16) -> Option<&CStr> {
        unsafe {
            let ptr = otSrpServerServiceGetSubTypeServiceNameAt(self.as_ot_ptr(), i);
            if ptr.is_null() { None } else { Some(CStr::from_ptr(ptr)) }
        }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetTxtData`](crate::otsys::otSrpServerServiceGetTxtData).
    pub fn txt_data(&self) -> &[u8] {
        let mut txt_data_len = 0u16;
        unsafe {
            let txt_data_ptr =
                otSrpServerServiceGetTxtData(self.as_ot_ptr(), &mut txt_data_len as *mut u16);

            if txt_data_ptr.is_null() || txt_data_len == 0 {
                return &[];
            }

            std::slice::from_raw_parts(txt_data_ptr, txt_data_len as usize)
        }
    }

    /// Returns iterator over all the DNS TXT entries.
    pub fn txt_entries(&self) -> DnsTxtEntryIterator<'_> {
        DnsTxtEntryIterator::try_new(self.txt_data()).unwrap()
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetWeight`](crate::otsys::otSrpServerServiceGetWeight).
    pub fn weight(&self) -> u16 {
        unsafe { otSrpServerServiceGetWeight(self.as_ot_ptr()) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetServiceName`](crate::otsys::otSrpServerServiceGetServiceName).
    pub fn service_name_cstr(&self) -> &CStr {
        unsafe { CStr::from_ptr(otSrpServerServiceGetServiceName(self.as_ot_ptr())) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetInstanceName`](crate::otsys::otSrpServerServiceGetInstanceName).
    pub fn instance_name_cstr(&self) -> &CStr {
        unsafe { CStr::from_ptr(otSrpServerServiceGetInstanceName(self.as_ot_ptr())) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetInstanceLabel`](crate::otsys::otSrpServerServiceGetInstanceLabel).
    pub fn instance_label_cstr(&self) -> &CStr {
        unsafe { CStr::from_ptr(otSrpServerServiceGetInstanceLabel(self.as_ot_ptr())) }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerServiceGetTtl`](crate::otsys::otSrpServerServiceGetTtl).
    pub fn ttl(&self) -> zx::MonotonicDuration {
        unsafe {
            zx::MonotonicDuration::from_seconds(otSrpServerServiceGetTtl(self.as_ot_ptr()).into())
        }
    }
}

/// The ID of a SRP service update transaction on the SRP Server.
///
/// Functional equivalent of
/// [`otsys::otSrpServerServiceUpdateId`](crate::otsys::otSrpServerServiceUpdateId).
#[derive(Debug, Hash, PartialEq, Eq, Clone)]
pub struct SrpServerServiceUpdateId(otSrpServerServiceUpdateId);

impl SrpServerServiceUpdateId {
    fn new(x: otSrpServerServiceUpdateId) -> Self {
        Self(x)
    }

    fn take(self) -> otSrpServerServiceUpdateId {
        self.0
    }
}

/// Server Methods from the [OpenThread SRP Module][1].
///
/// [1]: https://openthread.io/reference/group/api-srp
pub trait SrpServer {
    /// Functional equivalent of
    /// [`otsys::otSrpServerGetAddressMode`](crate::otsys::otSrpServerGetAddressMode).
    fn srp_server_get_address_mode(&self) -> SrpServerAddressMode;

    /// Functional equivalent of
    /// [`otsys::otSrpServerGetState`](crate::otsys::otSrpServerGetState).
    fn srp_server_get_state(&self) -> SrpServerState;

    /// Functional equivalent of
    /// [`otsys::otSrpServerGetPort`](crate::otsys::otSrpServerGetPort).
    fn srp_server_get_port(&self) -> u16;

    /// Functional equivalent of
    /// [`otsys::otSrpServerSetEnabled`](crate::otsys::otSrpServerSetEnabled).
    fn srp_server_set_enabled(&self, enabled: bool);

    /// Functional equivalent of
    /// [`otsys::otSrpServerSetLeaseConfig`](crate::otsys::otSrpServerSetLeaseConfig).
    fn srp_server_set_lease_config(&self, config: &SrpServerLeaseConfig) -> Result;

    /// Functional equivalent of
    /// [`otsys::otSrpServerSetEnabled`](crate::otsys::otSrpServerSetAutoEnableMode).
    fn srp_server_set_auto_enable_mode(&self, enabled: bool);

    /// Returns true if the SRP server is enabled.
    fn srp_server_is_enabled(&self) -> bool;

    /// Returns true if SRP server auto-enable mode is enabled.
    fn srp_server_is_auto_enable_mode(&self) -> bool;

    /// Returns true if the SRP server is running, false if it is stopped or disabled.
    fn srp_server_is_running(&self) -> bool;

    /// Functional equivalent of
    /// [`otsys::otSrpServerSetDomain`](crate::otsys::otSrpServerSetDomain).
    fn srp_server_set_domain(&self, domain: &CStr) -> Result;

    /// Functional equivalent of
    /// [`otsys::otSrpServerGetDomain`](crate::otsys::otSrpServerGetDomain).
    fn srp_server_get_domain(&self) -> &CStr;

    /// Functional equivalent of
    /// [`otsys::otSrpServerGetResponseCounters`](crate::otsys::otSrpServerGetResponseCounters).
    fn srp_server_get_response_counters(&self) -> &SrpServerResponseCounters;

    /// Functional equivalent of
    /// [`otsys::otSrpServerGetNextHost`](crate::otsys::otSrpServerGetNextHost).
    fn srp_server_next_host<'a>(
        &'a self,
        prev: Option<&'a SrpServerHost>,
    ) -> Option<&'a SrpServerHost>;

    /// Returns an iterator over the SRP hosts.
    fn srp_server_hosts(&self) -> SrpServerHostIterator<'_, Self>
    where
        Self: Sized,
    {
        SrpServerHostIterator { prev: None, ot_instance: self }
    }

    /// Functional equivalent of
    /// [`otsys::otSrpServerHandleServiceUpdateResult`](crate::otsys::otSrpServerHandleServiceUpdateResult).
    fn srp_server_handle_service_update_result(&self, id: SrpServerServiceUpdateId, result: Result);

    /// Functional equivalent of
    /// [`otsys::otSrpServerSetServiceUpdateHandler`](crate::otsys::otSrpServerSetServiceUpdateHandler).
    fn srp_server_set_service_update_fn<'a, F>(&'a self, f: Option<F>)
    where
        F: FnMut(&'a ot::Instance, SrpServerServiceUpdateId, &'a SrpServerHost, u32) + 'a;

    /// Functional equivalent of
    /// [`otsys::otSrpServerParseSubTypeServiceName`](crate::otsys::otSrpServerParseSubTypeServiceName).
    fn parse_label_from_subtype_service_name(
        &self,
        subtype_service_name: &CStr,
    ) -> Result<CString, Error>;
}

impl<T: SrpServer + Boxable> SrpServer for ot::Box<T> {
    fn srp_server_get_address_mode(&self) -> SrpServerAddressMode {
        self.as_ref().srp_server_get_address_mode()
    }

    fn srp_server_get_state(&self) -> SrpServerState {
        self.as_ref().srp_server_get_state()
    }

    fn srp_server_get_port(&self) -> u16 {
        self.as_ref().srp_server_get_port()
    }

    fn srp_server_set_auto_enable_mode(&self, enabled: bool) {
        self.as_ref().srp_server_set_auto_enable_mode(enabled)
    }

    fn srp_server_set_enabled(&self, enabled: bool) {
        self.as_ref().srp_server_set_enabled(enabled)
    }

    fn srp_server_set_lease_config(&self, config: &SrpServerLeaseConfig) -> Result {
        self.as_ref().srp_server_set_lease_config(config)
    }

    fn srp_server_is_enabled(&self) -> bool {
        self.as_ref().srp_server_is_enabled()
    }

    fn srp_server_is_auto_enable_mode(&self) -> bool {
        self.as_ref().srp_server_is_auto_enable_mode()
    }

    fn srp_server_is_running(&self) -> bool {
        self.as_ref().srp_server_is_running()
    }

    fn srp_server_set_domain(&self, domain: &CStr) -> Result {
        self.as_ref().srp_server_set_domain(domain)
    }

    fn srp_server_get_domain(&self) -> &CStr {
        self.as_ref().srp_server_get_domain()
    }

    fn srp_server_get_response_counters(&self) -> &SrpServerResponseCounters {
        self.as_ref().srp_server_get_response_counters()
    }

    fn srp_server_next_host<'a>(
        &'a self,
        prev: Option<&'a SrpServerHost>,
    ) -> Option<&'a SrpServerHost> {
        self.as_ref().srp_server_next_host(prev)
    }

    fn srp_server_handle_service_update_result(
        &self,
        id: SrpServerServiceUpdateId,
        result: Result,
    ) {
        self.as_ref().srp_server_handle_service_update_result(id, result)
    }

    fn srp_server_set_service_update_fn<'a, F>(&'a self, f: Option<F>)
    where
        F: FnMut(&'a ot::Instance, SrpServerServiceUpdateId, &'a SrpServerHost, u32) + 'a,
    {
        self.as_ref().srp_server_set_service_update_fn(f)
    }

    fn parse_label_from_subtype_service_name(
        &self,
        subtype_service_name: &CStr,
    ) -> Result<CString, Error> {
        self.as_ref().parse_label_from_subtype_service_name(subtype_service_name)
    }
}

impl SrpServer for Instance {
    fn srp_server_get_address_mode(&self) -> SrpServerAddressMode {
        unsafe {
            SrpServerAddressMode::from_u32(otSrpServerGetAddressMode(self.as_ot_ptr())).unwrap()
        }
    }

    fn srp_server_get_state(&self) -> SrpServerState {
        unsafe { SrpServerState::from_u32(otSrpServerGetState(self.as_ot_ptr())).unwrap() }
    }

    fn srp_server_get_port(&self) -> u16 {
        unsafe { otSrpServerGetPort(self.as_ot_ptr()) }
    }

    fn srp_server_set_auto_enable_mode(&self, enabled: bool) {
        unsafe { otSrpServerSetAutoEnableMode(self.as_ot_ptr(), enabled) }
    }

    fn srp_server_set_enabled(&self, enabled: bool) {
        unsafe { otSrpServerSetEnabled(self.as_ot_ptr(), enabled) }
    }

    fn srp_server_set_lease_config(&self, config: &SrpServerLeaseConfig) -> Result {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer and `config.as_ot_ptr()`
        // points to a valid `otSrpServerLeaseConfig`.
        Error::from(unsafe { otSrpServerSetLeaseConfig(self.as_ot_ptr(), config.as_ot_ptr()) })
            .into()
    }

    fn srp_server_is_enabled(&self) -> bool {
        #[allow(non_upper_case_globals)]
        match unsafe { otSrpServerGetState(self.as_ot_ptr()) } {
            OT_SRP_SERVER_STATE_DISABLED => false,
            OT_SRP_SERVER_STATE_RUNNING => true,
            OT_SRP_SERVER_STATE_STOPPED => true,
            _ => panic!("Unexpected value from otSrpServerGetState"),
        }
    }

    fn srp_server_is_auto_enable_mode(&self) -> bool {
        unsafe { otSrpServerIsAutoEnableMode(self.as_ot_ptr()) }
    }

    fn srp_server_is_running(&self) -> bool {
        #[allow(non_upper_case_globals)]
        match unsafe { otSrpServerGetState(self.as_ot_ptr()) } {
            OT_SRP_SERVER_STATE_DISABLED => false,
            OT_SRP_SERVER_STATE_RUNNING => true,
            OT_SRP_SERVER_STATE_STOPPED => false,
            _ => panic!("Unexpected value from otSrpServerGetState"),
        }
    }

    fn srp_server_set_domain(&self, domain: &CStr) -> Result {
        Error::from(unsafe { otSrpServerSetDomain(self.as_ot_ptr(), domain.as_ptr()) }).into()
    }

    fn srp_server_get_domain(&self) -> &CStr {
        unsafe { CStr::from_ptr(otSrpServerGetDomain(self.as_ot_ptr())) }
    }

    fn srp_server_get_response_counters(&self) -> &SrpServerResponseCounters {
        unsafe {
            SrpServerResponseCounters::ref_from_ot_ptr(otSrpServerGetResponseCounters(
                self.as_ot_ptr(),
            ))
            .unwrap()
        }
    }

    fn srp_server_next_host<'a>(
        &'a self,
        prev: Option<&'a SrpServerHost>,
    ) -> Option<&'a SrpServerHost> {
        let prev = prev.map(|x| x.as_ot_ptr()).unwrap_or(null());
        unsafe { SrpServerHost::ref_from_ot_ptr(otSrpServerGetNextHost(self.as_ot_ptr(), prev)) }
    }

    fn srp_server_handle_service_update_result(
        &self,
        id: SrpServerServiceUpdateId,
        result: Result,
    ) {
        unsafe {
            otSrpServerHandleServiceUpdateResult(
                self.as_ot_ptr(),
                id.take(),
                Error::from(result).into(),
            )
        }
    }

    fn srp_server_set_service_update_fn<'a, F>(&'a self, f: Option<F>)
    where
        F: FnMut(&'a ot::Instance, SrpServerServiceUpdateId, &'a SrpServerHost, u32) + 'a,
    {
        unsafe extern "C" fn _ot_srp_server_service_update_handler<'a, F>(
            id: otSrpServerServiceUpdateId,
            host: *const otSrpServerHost,
            timeout: u32,
            context: *mut ::std::os::raw::c_void,
        ) where
            F: FnMut(SrpServerServiceUpdateId, &'a SrpServerHost, u32) + 'a,
        {
            // Reconstitute a reference to our closure.
            let sender = unsafe { &mut *(context as *mut F) };

            sender(
                SrpServerServiceUpdateId::new(id),
                unsafe { SrpServerHost::ref_from_ot_ptr(host) }.unwrap(),
                timeout,
            )
        }

        // This helper func is just to allow us to get the type of the
        // wrapper closure (`f_wrapped`) so we can pass that type
        // as a type argument to `_ot_srp_server_service_update_handler`.
        fn get_service_update_handler<'a, X>(_: &X) -> otSrpServerServiceUpdateHandler
        where
            X: FnMut(SrpServerServiceUpdateId, &'a SrpServerHost, u32) + 'a,
        {
            Some(_ot_srp_server_service_update_handler::<X>)
        }

        let (fn_ptr, fn_box, cb): (_, _, otSrpServerServiceUpdateHandler) = if let Some(mut f) = f {
            // Grab a pointer to our ot::Instance for use below in the wrapper closure.
            let ot_instance_ptr = self.as_ot_ptr();

            // Wrap around `f` with a closure that fills in the `ot_instance` field, which we
            // won't have access to inside of `_ot_srp_server_service_update_handler::<_>`.
            let f_wrapped =
                move |id: SrpServerServiceUpdateId, host: &'a SrpServerHost, timeout: u32| {
                    // SAFETY: This ot::Instance will be passed to the original closure as
                    //         an argument. We know that it is valid because:
                    //         1. It is being called by the instance, so it must still be around.
                    //         2. By design there are no mutable references to the `ot::Instance`
                    //            in existence.
                    let ot_instance =
                        unsafe { ot::Instance::ref_from_ot_ptr(ot_instance_ptr) }.unwrap();
                    f(ot_instance, id, host, timeout)
                };

            // Since we don't have a way to directly refer to the type of the closure `f_wrapped`,
            // we need to use a helper function that can pass the type as a generic argument to
            // `_ot_srp_server_service_update_handler::<X>` as `X`.
            let service_update_handler = get_service_update_handler(&f_wrapped);

            let mut x = Box::new(f_wrapped);

            (
                x.as_mut() as *mut _ as *mut ::std::os::raw::c_void,
                Some(
                    x as Box<
                        dyn FnMut(ot::SrpServerServiceUpdateId, &'a ot::SrpServerHost, u32) + 'a,
                    >,
                ),
                service_update_handler,
            )
        } else {
            (std::ptr::null_mut() as *mut ::std::os::raw::c_void, None, None)
        };

        unsafe {
            otSrpServerSetServiceUpdateHandler(self.as_ot_ptr(), cb, fn_ptr);

            // Make sure our object eventually gets cleaned up.
            // Here we must also transmute our closure to have a 'static lifetime.
            // We need to do this because the borrow checker cannot infer the
            // proper lifetime for the singleton instance backing, but
            // this is guaranteed by the API.
            self.borrow_backing().srp_server_service_update_fn.set(std::mem::transmute::<
                Option<Box<dyn FnMut(SrpServerServiceUpdateId, &'a ot::SrpServerHost, u32) + 'a>>,
                Option<Box<dyn FnMut(SrpServerServiceUpdateId, &ot::SrpServerHost, u32) + 'static>>,
            >(fn_box));
        }
    }

    fn parse_label_from_subtype_service_name(
        &self,
        subtype_service_name: &CStr,
    ) -> Result<CString, Error> {
        let mut bytes = [0 as c_char; 256];

        // SAFETY: We are passing in valid pointers with a length one less than the array size.
        Error::from(unsafe {
            otSrpServerParseSubTypeServiceName(
                subtype_service_name.as_ptr(),
                (&mut bytes) as *mut c_char,
                255,
            )
        })
        .into_result()?;

        // SAFETY: `bytes` is guaranteed to be zero terminated because of the size of the array.
        Ok(unsafe { CStr::from_ptr(&bytes as *const c_char) }.to_owned())
    }
}

/// Represents the SRP server lease and key-lease bounds (in seconds).
///
/// Functional equivalent of
/// [`otsys::otSrpServerLeaseConfig`](crate::otsys::otSrpServerLeaseConfig).
#[derive(Debug, Default, Copy, Clone)]
#[repr(transparent)]
pub struct SrpServerLeaseConfig(pub otSrpServerLeaseConfig);
impl_ot_castable!(SrpServerLeaseConfig, otSrpServerLeaseConfig);

impl SrpServerLeaseConfig {
    /// Creates a new SRP server lease configuration with bounds in seconds.
    pub fn new(
        min_lease_secs: u32,
        max_lease_secs: u32,
        min_key_lease_secs: u32,
        max_key_lease_secs: u32,
    ) -> Self {
        Self(otSrpServerLeaseConfig {
            mMinLease: min_lease_secs,
            mMaxLease: max_lease_secs,
            mMinKeyLease: min_key_lease_secs,
            mMaxKeyLease: max_key_lease_secs,
        })
    }
}

/// Represents the lifecycle state of an SRP client host or service entry.
///
/// Functional equivalent of [`otsys::otSrpClientItemState`](crate::otsys::otSrpClientItemState).
#[derive(Debug, Copy, Clone, Eq, Ord, PartialOrd, PartialEq, num_derive::FromPrimitive)]
#[allow(missing_docs)]
pub enum SrpClientItemState {
    ToAdd = OT_SRP_CLIENT_ITEM_STATE_TO_ADD as isize,
    Adding = OT_SRP_CLIENT_ITEM_STATE_ADDING as isize,
    ToRefresh = OT_SRP_CLIENT_ITEM_STATE_TO_REFRESH as isize,
    Refreshing = OT_SRP_CLIENT_ITEM_STATE_REFRESHING as isize,
    ToRemove = OT_SRP_CLIENT_ITEM_STATE_TO_REMOVE as isize,
    Removing = OT_SRP_CLIENT_ITEM_STATE_REMOVING as isize,
    Registered = OT_SRP_CLIENT_ITEM_STATE_REGISTERED as isize,
    Removed = OT_SRP_CLIENT_ITEM_STATE_REMOVED as isize,
}

/// Represents the SRP client counters.
///
/// Functional equivalent of [`otsys::otSrpClientCounters`](crate::otsys::otSrpClientCounters).
#[derive(Debug, Default, Copy, Clone)]
#[repr(transparent)]
pub struct SrpClientCounters(pub otSrpClientCounters);
impl_ot_castable!(SrpClientCounters, otSrpClientCounters);

impl SrpClientCounters {
    /// Number of successful SRP updates acknowledged by the server.
    pub fn success(&self) -> u32 {
        self.0.mSuccess
    }

    /// Number of SRP updates rejected due to a duplicate name conflict.
    pub fn rejected_duplicate(&self) -> u32 {
        self.0.mRejectedDuplicate
    }

    /// Number of SRP updates rejected due to a security/signature error.
    pub fn rejected_security(&self) -> u32 {
        self.0.mRejectedSecurity
    }

    /// Number of SRP updates rejected for other server errors.
    pub fn rejected_other(&self) -> u32 {
        self.0.mRejectedOther
    }

    /// Number of SRP update requests that timed out waiting for a server response.
    pub fn timeouts(&self) -> u32 {
        self.0.mTimeouts
    }
}

/// Owned snapshot of the SRP client's host info.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SrpClientHostSnapshot {
    /// Configured host name, if set.
    pub name: Option<String>,
    /// Current registration state of the host.
    pub state: SrpClientItemState,
}

/// Owned snapshot of a service configured on the SRP client.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SrpClientServiceSnapshot {
    /// Service instance label.
    pub instance_name: String,
    /// Service type name (e.g. `_test._udp`).
    pub service_name: String,
    /// Subtype labels registered for this service.
    pub subtypes: Vec<String>,
    /// Service port number.
    pub port: u16,
    /// Current registration state of the service.
    pub state: SrpClientItemState,
}

sa::const_assert_eq!(std::mem::offset_of!(otSrpClientBuffersServiceEntry, mService), 0);

/// OpenThread SRP client callback that frees removed service entries back to the
/// `otSrpClientBuffers` pool.
///
/// # Safety
///
/// `context` must be a valid `*mut otInstance` pointer for the instance that registered this
/// callback, and every node reachable from `removed_services` must be an unlinked
/// `otSrpClientBuffersServiceEntry` previously allocated from that instance's buffer pool.
unsafe extern "C" fn free_removed_srp_client_services(
    error: otError,
    _host_info: *const otSrpClientHostInfo,
    _services: *const otSrpClientService,
    mut removed_services: *const otSrpClientService,
    context: *mut std::os::raw::c_void,
) {
    match Error::from(error).into_result() {
        Ok(()) => {}
        Err(err) => debug!(err:?; "SRP client callback reported error"),
    }
    let instance = context as *mut otInstance;
    while !removed_services.is_null() {
        // SAFETY: `removed_services` points to an `otSrpClientBuffersServiceEntry` whose first
        // field (`#[repr(C)]`, verified by `const_assert_eq!` above) is `mService`. Read `mNext`
        // before freeing.
        let next = unsafe { (*removed_services).mNext };
        let entry = removed_services as *mut otSrpClientBuffersServiceEntry;
        // SAFETY: `instance` is the `otInstance` registered in
        // `register_srp_client_cleanup_callback` and `entry` was allocated from its
        // `otSrpClientBuffers` pool and unlinked by OpenThread.
        unsafe { otSrpClientBuffersFreeService(instance, entry) };
        removed_services = next;
    }
}

/// Client Methods from the [OpenThread SRP Module][1].
///
/// [1]: https://openthread.io/reference/group/api-srp
pub trait SrpClient {
    /// Returns whether the SRP client is currently running.
    fn srp_client_is_running(&self) -> bool;

    /// Returns whether SRP client auto-start mode is enabled.
    fn srp_client_is_auto_start_mode_enabled(&self) -> bool;

    /// Enables or disables SRP client auto-start mode.
    fn srp_client_set_auto_start_mode(&self, enabled: bool);

    /// Stops the SRP client without clearing configured host or service entries.
    ///
    /// Also turns off auto-start mode, so the client will not restart automatically until
    /// `srp_client_set_auto_start_mode(true)` is called.
    fn srp_client_stop(&self);

    /// Returns the currently selected SRP server socket address (unspecified if stopped).
    ///
    /// # Panics
    ///
    /// Panics if OpenThread returns a null server address pointer.
    fn srp_client_get_server_address(&self) -> SockAddr;

    /// Sets the requested SRP lease interval in seconds.
    fn srp_client_set_lease_interval(&self, interval_secs: u32);

    /// Sets the requested SRP key-lease interval in seconds.
    fn srp_client_set_key_lease_interval(&self, interval_secs: u32);

    /// Validates inputs up front and sets the SRP client host name and IPv6 addresses using
    /// OpenThread's persisted buffers.
    ///
    /// Host name and addresses are applied in separate OpenThread calls without rollback.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidArgs` if `name` is empty or exceeds the OpenThread host-name buffer
    /// or if `addresses` is empty, `Error::NoBufs` if `addresses` exceeds the OpenThread
    /// host-address buffer capacity, or `Error::InvalidState` if the host is not in `ToAdd` or
    /// `Removed` state.
    fn srp_client_set_host(&self, name: &CStr, addresses: &[Ip6Address]) -> Result;

    /// Allocates a service entry from OpenThread's buffer pool and registers it with the client.
    ///
    /// # Errors
    ///
    /// Returns `Error::NoBufs` if the service or subtype buffer pool is exhausted,
    /// `Error::InvalidArgs` if names/subtypes are empty or exceed the entry string buffers, or
    /// `Error::Already` if a matching service is already added.
    fn srp_client_add_service(
        &self,
        instance_name: &CStr,
        service_name: &CStr,
        subtypes: &[&CStr],
        port: u16,
    ) -> Result;

    /// Marks a service for removal (unregistration) with the SRP server.
    ///
    /// # Errors
    ///
    /// Returns `Error::NotFound` if no matching service exists on the client.
    fn srp_client_remove_service(&self, instance_name: &CStr, service_name: &CStr) -> Result;

    /// Immediately removes a service locally without notifying the SRP server and frees its entry.
    ///
    /// # Errors
    ///
    /// Returns `Error::NotFound` if no matching service exists on the client.
    fn srp_client_clear_service(&self, instance_name: &CStr, service_name: &CStr) -> Result;

    /// Marks the host and all its services for removal (unregistration) with the SRP server.
    ///
    /// Note: if the host is still in `ToAdd` (not yet registered) and `send_unreg_to_server` is
    /// `false`, OpenThread removes the host immediately but leaves its services in `ToRemove`, so
    /// they remain allocated in the buffer pool until `srp_client_clear_host_and_services()` (or
    /// `srp_client_clear_service()`) is called. On a stopped client, that same path also
    /// transitions OpenThread's internal state to running (`Updated`), preventing auto-start from
    /// selecting a server until the client is stopped and auto-start is re-enabled.
    ///
    /// # Errors
    ///
    /// Returns `Error::Already` if the host is already removed.
    fn srp_client_remove_host_and_services(
        &self,
        remove_key_lease: bool,
        send_unreg_to_server: bool,
    ) -> Result;

    /// Immediately clears the host and all services locally and frees all pooled service entries.
    fn srp_client_clear_host_and_services(&self);

    /// Returns a snapshot of the SRP client's current host name and state.
    ///
    /// # Panics
    ///
    /// Panics if OpenThread reports an unrecognized `otSrpClientItemState` value.
    fn srp_client_get_host_info(&self) -> SrpClientHostSnapshot;

    /// Returns snapshots of all services currently configured on the SRP client.
    ///
    /// # Panics
    ///
    /// Panics if OpenThread reports a null service or instance name pointer, or an unrecognized
    /// `otSrpClientItemState` value.
    fn srp_client_get_services(&self) -> Vec<SrpClientServiceSnapshot>;

    /// Returns the SRP client update counters.
    ///
    /// # Panics
    ///
    /// Panics if OpenThread returns a null counters pointer.
    fn srp_client_get_counters(&self) -> SrpClientCounters;
}

impl<T: SrpClient + Boxable> SrpClient for ot::Box<T> {
    fn srp_client_is_running(&self) -> bool {
        self.as_ref().srp_client_is_running()
    }

    fn srp_client_is_auto_start_mode_enabled(&self) -> bool {
        self.as_ref().srp_client_is_auto_start_mode_enabled()
    }

    fn srp_client_set_auto_start_mode(&self, enabled: bool) {
        self.as_ref().srp_client_set_auto_start_mode(enabled)
    }

    fn srp_client_stop(&self) {
        self.as_ref().srp_client_stop()
    }

    fn srp_client_get_server_address(&self) -> SockAddr {
        self.as_ref().srp_client_get_server_address()
    }

    fn srp_client_set_lease_interval(&self, interval_secs: u32) {
        self.as_ref().srp_client_set_lease_interval(interval_secs)
    }

    fn srp_client_set_key_lease_interval(&self, interval_secs: u32) {
        self.as_ref().srp_client_set_key_lease_interval(interval_secs)
    }

    fn srp_client_set_host(&self, name: &CStr, addresses: &[Ip6Address]) -> Result {
        self.as_ref().srp_client_set_host(name, addresses)
    }

    fn srp_client_add_service(
        &self,
        instance_name: &CStr,
        service_name: &CStr,
        subtypes: &[&CStr],
        port: u16,
    ) -> Result {
        self.as_ref().srp_client_add_service(instance_name, service_name, subtypes, port)
    }

    fn srp_client_remove_service(&self, instance_name: &CStr, service_name: &CStr) -> Result {
        self.as_ref().srp_client_remove_service(instance_name, service_name)
    }

    fn srp_client_clear_service(&self, instance_name: &CStr, service_name: &CStr) -> Result {
        self.as_ref().srp_client_clear_service(instance_name, service_name)
    }

    fn srp_client_remove_host_and_services(
        &self,
        remove_key_lease: bool,
        send_unreg_to_server: bool,
    ) -> Result {
        self.as_ref().srp_client_remove_host_and_services(remove_key_lease, send_unreg_to_server)
    }

    fn srp_client_clear_host_and_services(&self) {
        self.as_ref().srp_client_clear_host_and_services()
    }

    fn srp_client_get_host_info(&self) -> SrpClientHostSnapshot {
        self.as_ref().srp_client_get_host_info()
    }

    fn srp_client_get_services(&self) -> Vec<SrpClientServiceSnapshot> {
        self.as_ref().srp_client_get_services()
    }

    fn srp_client_get_counters(&self) -> SrpClientCounters {
        self.as_ref().srp_client_get_counters()
    }
}

impl Instance {
    fn find_srp_client_service(
        &self,
        instance_name: &CStr,
        service_name: &CStr,
    ) -> Option<*mut otSrpClientService> {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        let mut ptr = unsafe { otSrpClientGetServices(self.as_ot_ptr()) };
        while !ptr.is_null() {
            // SAFETY: `otSrpClientGetServices` returns a valid OpenThread-managed linked list.
            let svc = unsafe { &*ptr };
            // SAFETY: Non-NULL `mInstanceName` is a valid NUL-terminated C string owned by
            // OpenThread for the duration of this borrow.
            let inst_matches = !svc.mInstanceName.is_null()
                && unsafe { CStr::from_ptr(svc.mInstanceName) } == instance_name;
            // SAFETY: Non-NULL `mName` is a valid NUL-terminated C string owned by OpenThread for
            // the duration of this borrow.
            let name_matches =
                !svc.mName.is_null() && unsafe { CStr::from_ptr(svc.mName) } == service_name;
            if inst_matches && name_matches {
                return Some(ptr as *mut otSrpClientService);
            }
            ptr = svc.mNext;
        }
        None
    }

    /// Registers the cleanup callback once during `Instance::new()` so removed service entries are
    /// freed before any CLI session starts.
    ///
    /// Called only at instance creation because `otCliInit` registers OpenThread's CLI SRP client
    /// callback once on first CLI initialization and `srp client callback enable` does not
    /// re-register it; once installed, the CLI callback takes over and still frees removed entries
    /// to the same `otSrpClientBuffers` pool.
    pub(crate) fn register_srp_client_cleanup_callback(&self) {
        // SAFETY: `self.as_ot_ptr()` remains valid for the lifetime of the OpenThread instance.
        unsafe {
            otSrpClientSetCallback(
                self.as_ot_ptr(),
                Some(free_removed_srp_client_services),
                self.as_ot_ptr() as *mut std::os::raw::c_void,
            );
        }
    }
}

impl SrpClient for Instance {
    fn srp_client_is_running(&self) -> bool {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        unsafe { otSrpClientIsRunning(self.as_ot_ptr()) }
    }

    fn srp_client_is_auto_start_mode_enabled(&self) -> bool {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        unsafe { otSrpClientIsAutoStartModeEnabled(self.as_ot_ptr()) }
    }

    fn srp_client_set_auto_start_mode(&self, enabled: bool) {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer; a NULL callback disables
        // auto-start notifications.
        unsafe {
            if enabled {
                otSrpClientEnableAutoStartMode(self.as_ot_ptr(), None, std::ptr::null_mut());
            } else {
                otSrpClientDisableAutoStartMode(self.as_ot_ptr());
            }
        }
    }

    fn srp_client_stop(&self) {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        unsafe { otSrpClientStop(self.as_ot_ptr()) }
    }

    fn srp_client_get_server_address(&self) -> SockAddr {
        // SAFETY: `otSrpClientGetServerAddress` always returns a non-NULL pointer.
        *unsafe { SockAddr::ref_from_ot_ptr(otSrpClientGetServerAddress(self.as_ot_ptr())) }
            .expect("otSrpClientGetServerAddress returned null")
    }

    fn srp_client_set_lease_interval(&self, interval_secs: u32) {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        unsafe { otSrpClientSetLeaseInterval(self.as_ot_ptr(), interval_secs) }
    }

    fn srp_client_set_key_lease_interval(&self, interval_secs: u32) {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        unsafe { otSrpClientSetKeyLeaseInterval(self.as_ot_ptr(), interval_secs) }
    }

    fn srp_client_set_host(&self, name: &CStr, addresses: &[Ip6Address]) -> Result {
        if name.to_bytes().is_empty() || addresses.is_empty() {
            return Err(Error::InvalidArgs);
        }
        if !matches!(
            self.srp_client_get_host_info().state,
            SrpClientItemState::ToAdd | SrpClientItemState::Removed
        ) {
            return Err(Error::InvalidState);
        }
        let bytes = name.to_bytes_with_nul();
        let mut buf_size: u16 = 0;
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer and `buf_size` is a valid
        // out-parameter.
        let host_buf =
            unsafe { otSrpClientBuffersGetHostNameString(self.as_ot_ptr(), &mut buf_size) };
        if host_buf.is_null() || bytes.len() > usize::from(buf_size) {
            return Err(Error::InvalidArgs);
        }
        let mut array_len: u8 = 0;
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer and `array_len` is a valid
        // out-parameter.
        let addr_array =
            unsafe { otSrpClientBuffersGetHostAddressesArray(self.as_ot_ptr(), &mut array_len) };
        if addr_array.is_null() || addresses.len() > usize::from(array_len) {
            return Err(Error::NoBufs);
        }
        let count = u8::try_from(addresses.len()).map_err(|_| Error::NoBufs)?;

        // SAFETY: `host_buf` is a non-NULL, initialized `buf_size`-byte buffer owned by
        // `otInstance`, accessed exclusively while the slice is live.
        let host_slice =
            unsafe { std::slice::from_raw_parts_mut(host_buf.cast::<u8>(), usize::from(buf_size)) };
        host_slice[..bytes.len()].copy_from_slice(bytes);
        // SAFETY: `addr_array` is a non-NULL, aligned, initialized array of `array_len`
        // `otIp6Address` entries owned by `otInstance`, accessed exclusively while live.
        let addr_slice =
            unsafe { std::slice::from_raw_parts_mut(addr_array, usize::from(array_len)) };
        for (dst, &addr) in addr_slice.iter_mut().zip(addresses) {
            *dst = addr.into_ot();
        }

        // SAFETY: `host_buf` is NUL-terminated, owned by OpenThread's `otSrpClientBuffers` pool,
        // and persists for the lifetime of `otInstance`.
        Error::from(unsafe { otSrpClientSetHostName(self.as_ot_ptr(), host_buf) }).into_result()?;
        // SAFETY: `addr_array` holds `count` initialized addresses, is owned by OpenThread's
        // `otSrpClientBuffers` pool, and persists for the lifetime of `otInstance`.
        Error::from(unsafe { otSrpClientSetHostAddresses(self.as_ot_ptr(), addr_array, count) })
            .into()
    }

    fn srp_client_add_service(
        &self,
        instance_name: &CStr,
        service_name: &CStr,
        subtypes: &[&CStr],
        port: u16,
    ) -> Result {
        if instance_name.to_bytes().is_empty()
            || service_name.to_bytes().is_empty()
            || subtypes.iter().any(|s| s.to_bytes().is_empty())
        {
            return Err(Error::InvalidArgs);
        }
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        let entry = unsafe { otSrpClientBuffersAllocateService(self.as_ot_ptr()) };
        if entry.is_null() {
            return Err(Error::NoBufs);
        }
        let instance = self.as_ot_ptr();
        let guard = scopeguard::guard(entry, |entry| {
            // SAFETY: `entry` was allocated from `instance`'s `otSrpClientBuffers` pool and has
            // not been handed off to OpenThread.
            unsafe { otSrpClientBuffersFreeService(instance, entry) };
        });

        let inst_bytes = instance_name.to_bytes_with_nul();
        let mut inst_size: u16 = 0;
        // SAFETY: `entry` was allocated by `otSrpClientBuffersAllocateService` and `inst_size` is
        // a valid out-parameter.
        let inst_buf =
            unsafe { otSrpClientBuffersGetServiceEntryInstanceNameString(entry, &mut inst_size) };
        if inst_buf.is_null() || inst_bytes.len() > usize::from(inst_size) {
            return Err(Error::InvalidArgs);
        }
        // SAFETY: `inst_buf` is a non-NULL, zero-initialized `inst_size`-byte buffer exclusively
        // owned via `guard`.
        let inst_slice = unsafe {
            std::slice::from_raw_parts_mut(inst_buf.cast::<u8>(), usize::from(inst_size))
        };
        inst_slice[..inst_bytes.len()].copy_from_slice(inst_bytes);

        let svc_bytes = service_name.to_bytes_with_nul();
        let total_svc_len = subtypes
            .iter()
            .try_fold(svc_bytes.len(), |acc, s| acc.checked_add(s.to_bytes_with_nul().len()))
            .ok_or(Error::InvalidArgs)?;
        let mut svc_size: u16 = 0;
        // SAFETY: `entry` is valid and `svc_size` is a valid out-parameter.
        let svc_buf =
            unsafe { otSrpClientBuffersGetServiceEntryServiceNameString(entry, &mut svc_size) };
        if svc_buf.is_null() || total_svc_len > usize::from(svc_size) {
            return Err(Error::InvalidArgs);
        }
        {
            // SAFETY: `svc_buf` is a non-NULL, zero-initialized `svc_size`-byte buffer exclusively
            // owned via `guard`.
            let svc_slice = unsafe {
                std::slice::from_raw_parts_mut(svc_buf.cast::<u8>(), usize::from(svc_size))
            };
            svc_slice[..svc_bytes.len()].copy_from_slice(svc_bytes);
            let mut offset = svc_bytes.len();
            for sub in subtypes {
                let sub_bytes = sub.to_bytes_with_nul();
                svc_slice[offset..offset + sub_bytes.len()].copy_from_slice(sub_bytes);
                offset += sub_bytes.len();
            }
        }

        if !subtypes.is_empty() {
            let mut array_len: u16 = 0;
            // SAFETY: `entry` is valid and `array_len` is a valid out-parameter.
            let sub_array =
                unsafe { otSrpClientBuffersGetSubTypeLabelsArray(entry, &mut array_len) };
            // Reserve the trailing slot for the required `NULL` sentinel.
            if sub_array.is_null()
                || subtypes.len().checked_add(1).is_none_or(|n| n > usize::from(array_len))
            {
                return Err(Error::NoBufs);
            }
            // SAFETY: `sub_array` is a non-NULL, aligned, zero-initialized array of `array_len`
            // pointers exclusively owned via `guard`.
            let sub_slice =
                unsafe { std::slice::from_raw_parts_mut(sub_array, usize::from(array_len)) };
            let mut offset = svc_bytes.len();
            for (idx, sub) in subtypes.iter().enumerate() {
                // SAFETY: `offset < total_svc_len <= svc_size` and the `svc_slice` borrow has
                // ended, so `svc_buf.add(offset)` points to the NUL-terminated subtype string.
                sub_slice[idx] = unsafe { svc_buf.add(offset) };
                offset += sub.to_bytes_with_nul().len();
            }
            sub_slice[subtypes.len()] = null();
        }

        // SAFETY: `entry` is valid and exclusively owned until `otSrpClientAddService` succeeds.
        unsafe {
            (*entry).mService.mPort = port;
            (*entry).mService.mNumTxtEntries = 0;
        }
        // SAFETY: `self.as_ot_ptr()` is valid and `entry` is an initialized
        // `otSrpClientBuffersServiceEntry` whose `mService` field is at offset 0 (asserted above);
        // casting `entry` directly preserves full allocation provenance for later freeing.
        Error::from(unsafe {
            otSrpClientAddService(self.as_ot_ptr(), entry.cast::<otSrpClientService>())
        })
        .into_result()?;

        // OpenThread now tracks `entry` until removal/clear; do not free it on return.
        let _entry = scopeguard::ScopeGuard::into_inner(guard);
        Ok(())
    }

    fn srp_client_remove_service(&self, instance_name: &CStr, service_name: &CStr) -> Result {
        let svc =
            self.find_srp_client_service(instance_name, service_name).ok_or(Error::NotFound)?;
        // SAFETY: `self.as_ot_ptr()` is valid and `svc` came from `otSrpClientGetServices` on this
        // instance.
        Error::from(unsafe { otSrpClientRemoveService(self.as_ot_ptr(), svc) }).into()
    }

    fn srp_client_clear_service(&self, instance_name: &CStr, service_name: &CStr) -> Result {
        let svc =
            self.find_srp_client_service(instance_name, service_name).ok_or(Error::NotFound)?;
        // SAFETY: `self.as_ot_ptr()` is valid and `svc` came from `otSrpClientGetServices` on this
        // instance.
        Error::from(unsafe { otSrpClientClearService(self.as_ot_ptr(), svc) }).into_result()?;
        // SAFETY: `otSrpClientClearService` unlinks `svc` without invoking the removal callback.
        // The cast is valid because every `otSrpClientService` added on this instance (via these
        // bindings or the OpenThread CLI) is allocated from `otSrpClientBuffers`, with `mService`
        // at offset 0 (asserted above).
        unsafe {
            otSrpClientBuffersFreeService(
                self.as_ot_ptr(),
                svc as *mut otSrpClientBuffersServiceEntry,
            );
        }
        Ok(())
    }

    fn srp_client_remove_host_and_services(
        &self,
        remove_key_lease: bool,
        send_unreg_to_server: bool,
    ) -> Result {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        Error::from(unsafe {
            otSrpClientRemoveHostAndServices(
                self.as_ot_ptr(),
                remove_key_lease,
                send_unreg_to_server,
            )
        })
        .into()
    }

    fn srp_client_clear_host_and_services(&self) {
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer; clearing detaches all
        // services from OpenThread before freeing the buffer pool.
        unsafe {
            otSrpClientClearHostAndServices(self.as_ot_ptr());
            otSrpClientBuffersFreeAllServices(self.as_ot_ptr());
        }
    }

    fn srp_client_get_host_info(&self) -> SrpClientHostSnapshot {
        // SAFETY: `otSrpClientGetHostInfo` always returns a non-NULL pointer.
        let info = unsafe { &*otSrpClientGetHostInfo(self.as_ot_ptr()) };
        let name = if info.mName.is_null() {
            None
        } else {
            // SAFETY: Non-NULL `mName` is a valid NUL-terminated C string owned by OpenThread.
            Some(unsafe { CStr::from_ptr(info.mName) }.to_string_lossy().into_owned())
        };
        let state = SrpClientItemState::from_u32(info.mState)
            .unwrap_or_else(|| panic!("unknown otSrpClientItemState: {}", info.mState));
        SrpClientHostSnapshot { name, state }
    }

    fn srp_client_get_services(&self) -> Vec<SrpClientServiceSnapshot> {
        let mut services = Vec::new();
        // SAFETY: `self.as_ot_ptr()` is a valid `otInstance` pointer.
        let mut ptr = unsafe { otSrpClientGetServices(self.as_ot_ptr()) };
        while !ptr.is_null() {
            // SAFETY: `otSrpClientGetServices` returns a valid OpenThread-managed linked list.
            let svc = unsafe { &*ptr };
            assert!(!svc.mInstanceName.is_null(), "SRP client service mInstanceName is null");
            // SAFETY: Non-NULL `mInstanceName` is a valid NUL-terminated C string owned by
            // OpenThread.
            let instance_name =
                unsafe { CStr::from_ptr(svc.mInstanceName) }.to_string_lossy().into_owned();
            assert!(!svc.mName.is_null(), "SRP client service mName is null");
            // SAFETY: Non-NULL `mName` is a valid NUL-terminated C string owned by OpenThread.
            let service_name = unsafe { CStr::from_ptr(svc.mName) }.to_string_lossy().into_owned();
            let mut subtypes = Vec::new();
            if !svc.mSubTypeLabels.is_null() {
                let mut sub_ptr = svc.mSubTypeLabels;
                loop {
                    // SAFETY: Non-NULL `mSubTypeLabels` points to a NULL-terminated array of valid
                    // NUL-terminated C strings owned by OpenThread.
                    let label = unsafe { *sub_ptr };
                    if label.is_null() {
                        break;
                    }
                    // SAFETY: `label` is a non-NULL NUL-terminated C string from `mSubTypeLabels`.
                    subtypes.push(unsafe { CStr::from_ptr(label) }.to_string_lossy().into_owned());
                    // SAFETY: `sub_ptr` has not reached the terminating NULL element, so advancing
                    // by one stays within the NULL-terminated array.
                    sub_ptr = unsafe { sub_ptr.add(1) };
                }
            }
            let state = SrpClientItemState::from_u32(svc.mState)
                .unwrap_or_else(|| panic!("unknown otSrpClientItemState: {}", svc.mState));
            services.push(SrpClientServiceSnapshot {
                instance_name,
                service_name,
                subtypes,
                port: svc.mPort,
                state,
            });
            ptr = svc.mNext;
        }
        services
    }

    fn srp_client_get_counters(&self) -> SrpClientCounters {
        // SAFETY: `otSrpClientGetCounters` always returns a non-NULL pointer.
        *unsafe { SrpClientCounters::ref_from_ot_ptr(otSrpClientGetCounters(self.as_ot_ptr())) }
            .expect("otSrpClientGetCounters returned null")
    }
}
