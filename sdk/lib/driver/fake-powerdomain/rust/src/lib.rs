// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_driver_framework as fdf;
use fidl_next::Responder;
use fidl_next_fuchsia_hardware_powerdomain::{self as fpowerdomain, DomainServerHandler};
use fuchsia_async as fasync;
use fuchsia_component::server::{ServiceFs, ServiceObjTrait};
use fuchsia_sync::Mutex;
use std::sync::Arc;

/// One-shot or sticky injected error occupying a single shared slot.
#[derive(Clone, Copy, Default)]
enum InjectedError {
    #[default]
    None,
    Once(zx::Status),
    Always(zx::Status),
}

impl InjectedError {
    fn from_option(error: Option<zx::Status>) -> Self {
        match error {
            Some(status) => Self::Always(status),
            None => Self::None,
        }
    }

    fn take(&mut self) -> Option<zx::Status> {
        match *self {
            Self::None => None,
            Self::Once(status) => {
                *self = Self::None;
                Some(status)
            }
            Self::Always(status) => Some(status),
        }
    }
}

#[derive(Default)]
struct FakePowerDomainState {
    ref_count: u32,
    enable_calls: u32,
    disable_calls: u32,
    enable_error: InjectedError,
    disable_error: InjectedError,
}

#[derive(Clone, Default)]
pub struct FakePowerDomain {
    state: Arc<Mutex<FakePowerDomainState>>,
}

impl FakePowerDomain {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether at least one reference is held (`ref_count() > 0`), matching `IsEnabled`.
    pub fn enabled(&self) -> bool {
        self.state.lock().ref_count > 0
    }

    pub fn ref_count(&self) -> u32 {
        self.state.lock().ref_count
    }

    pub fn enable_calls(&self) -> u32 {
        self.state.lock().enable_calls
    }

    pub fn disable_calls(&self) -> u32 {
        self.state.lock().disable_calls
    }

    /// Sets a sticky `Enable` error (`None` also clears any pending [`Self::fail_next_enable`]).
    pub fn set_enable_error(&self, error: Option<zx::Status>) {
        self.state.lock().enable_error = InjectedError::from_option(error);
    }

    /// Fails the next `Enable` call with `status` (sharing a slot with [`Self::set_enable_error`]).
    pub fn fail_next_enable(&self, status: zx::Status) {
        self.state.lock().enable_error = InjectedError::Once(status);
    }

    /// Sets a sticky `Disable` error (`None` also clears any pending [`Self::fail_next_disable`]).
    /// A failed `Disable` keeps the reference count unchanged, matching the provider contract.
    pub fn set_disable_error(&self, error: Option<zx::Status>) {
        self.state.lock().disable_error = InjectedError::from_option(error);
    }

    /// Fails the next `Disable` call with `status`, keeping the reference count unchanged
    /// (sharing a slot with [`Self::set_disable_error`]).
    pub fn fail_next_disable(&self, status: zx::Status) {
        self.state.lock().disable_error = InjectedError::Once(status);
    }

    pub fn connect(&self, scope: &fasync::ScopeHandle) -> fidl_next::Client<fpowerdomain::Domain> {
        let (client_end, server_end) = fidl_next::fuchsia::create_channel();
        server_end.spawn_on(FakePowerDomainServer { state: self.state.clone() }, scope);
        client_end.spawn_on(scope)
    }

    pub fn serve<O: ServiceObjTrait>(
        &self,
        service_fs: &mut ServiceFs<O>,
        scope: fasync::ScopeHandle,
        instance_name: &str,
    ) -> fdf::Offer {
        fdf_component::ServiceOffer::<fpowerdomain::Service>::new_next()
            .add_default_named_next(
                service_fs,
                instance_name,
                FakePowerDomainService { state: self.state.clone(), scope },
            )
            .build_zircon_offer_next()
    }
}

struct FakePowerDomainService {
    state: Arc<Mutex<FakePowerDomainState>>,
    scope: fasync::ScopeHandle,
}

impl fpowerdomain::ServiceHandler for FakePowerDomainService {
    fn domain(&self, server_end: fidl_next::ServerEnd<fpowerdomain::Domain>) {
        server_end.spawn_on(FakePowerDomainServer { state: self.state.clone() }, &self.scope);
    }
}

struct FakePowerDomainServer {
    state: Arc<Mutex<FakePowerDomainState>>,
}

impl DomainServerHandler for FakePowerDomainServer {
    async fn enable(&mut self, responder: Responder<fpowerdomain::domain::Enable>) {
        let result = {
            let mut state = self.state.lock();
            state.enable_calls += 1;
            match state.enable_error.take() {
                Some(status) => Err(status),
                None => {
                    state.ref_count += 1;
                    Ok(())
                }
            }
        };
        let _ = responder.respond_with(result).await;
    }

    async fn disable(&mut self, responder: Responder<fpowerdomain::domain::Disable>) {
        let result = {
            let mut state = self.state.lock();
            state.disable_calls += 1;
            match state.disable_error.take() {
                Some(status) => Err(status),
                None => match state.ref_count.checked_sub(1) {
                    Some(new_count) => {
                        state.ref_count = new_count;
                        Ok(())
                    }
                    None => Err(zx::Status::BAD_STATE),
                },
            }
        };
        let _ = responder.respond_with(result).await;
    }

    async fn is_enabled(&mut self, responder: Responder<fpowerdomain::domain::IsEnabled>) {
        let enabled = self.state.lock().ref_count > 0;
        let _ = responder.respond(enabled).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    async fn ref_counting_and_error_injection() {
        let scope = fasync::Scope::new_with_name("test");
        let domain = FakePowerDomain::new();
        let client = domain.connect(&scope.to_handle());

        assert!(!domain.enabled());
        assert_eq!(domain.ref_count(), 0);
        assert!(!client.is_enabled().await.unwrap().unwrap().enabled);

        domain.fail_next_enable(zx::Status::BAD_STATE);
        assert_eq!(client.enable().await.unwrap(), Err(zx::Status::BAD_STATE));
        assert!(!domain.enabled());
        assert_eq!(domain.enable_calls(), 1);

        domain.set_enable_error(Some(zx::Status::TIMED_OUT));
        assert_eq!(client.enable().await.unwrap(), Err(zx::Status::TIMED_OUT));
        assert_eq!(client.enable().await.unwrap(), Err(zx::Status::TIMED_OUT));
        assert!(!domain.enabled());
        assert_eq!(domain.ref_count(), 0);
        assert_eq!(domain.enable_calls(), 3);

        domain.set_enable_error(None);
        client.enable().await.unwrap().unwrap();
        client.enable().await.unwrap().unwrap();
        assert!(domain.enabled());
        assert_eq!(domain.ref_count(), 2);
        assert_eq!(domain.enable_calls(), 5);
        assert!(client.is_enabled().await.unwrap().unwrap().enabled);

        domain.set_disable_error(Some(zx::Status::TIMED_OUT));
        assert_eq!(client.disable().await.unwrap(), Err(zx::Status::TIMED_OUT));
        assert_eq!(domain.ref_count(), 2);
        assert_eq!(domain.disable_calls(), 1);

        domain.set_disable_error(None);
        client.disable().await.unwrap().unwrap();
        assert!(domain.enabled());
        assert_eq!(domain.ref_count(), 1);

        domain.fail_next_disable(zx::Status::IO);
        assert_eq!(client.disable().await.unwrap(), Err(zx::Status::IO));
        assert_eq!(domain.ref_count(), 1);

        client.disable().await.unwrap().unwrap();
        assert!(!domain.enabled());
        assert_eq!(domain.ref_count(), 0);
        assert_eq!(domain.disable_calls(), 4);

        assert_eq!(client.disable().await.unwrap(), Err(zx::Status::BAD_STATE));
        assert!(!domain.enabled());
        assert_eq!(domain.ref_count(), 0);
        assert_eq!(domain.disable_calls(), 5);
    }
}
