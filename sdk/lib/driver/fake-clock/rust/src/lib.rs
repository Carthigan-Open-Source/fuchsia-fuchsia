// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_driver_framework as fdf;
use fidl_next::{Request, Responder};
use fidl_next_fuchsia_hardware_clock::{self as fclock, ClockServerHandler};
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
struct FakeClockState {
    ref_count: u32,
    enable_calls: u32,
    disable_calls: u32,
    rate: u64,
    rate_locked: bool,
    enable_error: InjectedError,
    disable_error: InjectedError,
    get_rate_error: InjectedError,
}

#[derive(Clone, Default)]
pub struct FakeClock {
    state: Arc<Mutex<FakeClockState>>,
}

impl FakeClock {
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

    pub fn rate(&self) -> u64 {
        self.state.lock().rate
    }

    pub fn set_rate(&self, hz: u64) {
        self.state.lock().rate = hz;
    }

    /// When `true`, `SetRate` requests succeed without changing the clock rate.
    pub fn set_rate_locked(&self, locked: bool) {
        self.state.lock().rate_locked = locked;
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

    /// Sets a sticky `GetRate` error (`None` also clears any pending [`Self::fail_next_get_rate`]).
    pub fn set_get_rate_error(&self, error: Option<zx::Status>) {
        self.state.lock().get_rate_error = InjectedError::from_option(error);
    }

    /// Fails the next `GetRate` call with `status` (sharing a slot with
    /// [`Self::set_get_rate_error`]).
    pub fn fail_next_get_rate(&self, status: zx::Status) {
        self.state.lock().get_rate_error = InjectedError::Once(status);
    }

    pub fn connect(&self, scope: &fasync::ScopeHandle) -> fidl_next::Client<fclock::Clock> {
        let (client_end, server_end) = fidl_next::fuchsia::create_channel();
        server_end.spawn_on(FakeClockServer { state: self.state.clone() }, scope);
        client_end.spawn_on(scope)
    }

    pub fn serve<O: ServiceObjTrait>(
        &self,
        service_fs: &mut ServiceFs<O>,
        scope: fasync::ScopeHandle,
        instance_name: &str,
    ) -> fdf::Offer {
        fdf_component::ServiceOffer::<fclock::Service>::new_next()
            .add_default_named_next(
                service_fs,
                instance_name,
                FakeClockService { state: self.state.clone(), scope },
            )
            .build_zircon_offer_next()
    }
}

struct FakeClockService {
    state: Arc<Mutex<FakeClockState>>,
    scope: fasync::ScopeHandle,
}

impl fclock::ServiceHandler for FakeClockService {
    fn clock(&self, server_end: fidl_next::ServerEnd<fclock::Clock>) {
        server_end.spawn_on(FakeClockServer { state: self.state.clone() }, &self.scope);
    }
}

struct FakeClockServer {
    state: Arc<Mutex<FakeClockState>>,
}

impl ClockServerHandler for FakeClockServer {
    async fn enable(&mut self, responder: Responder<fclock::clock::Enable>) {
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

    async fn disable(&mut self, responder: Responder<fclock::clock::Disable>) {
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

    async fn is_enabled(&mut self, responder: Responder<fclock::clock::IsEnabled>) {
        let enabled = self.state.lock().ref_count > 0;
        let _ = responder.respond(enabled).await;
    }

    async fn set_rate(
        &mut self,
        request: Request<fclock::clock::SetRate>,
        responder: Responder<fclock::clock::SetRate>,
    ) {
        {
            let mut state = self.state.lock();
            if !state.rate_locked {
                state.rate = request.payload().hz;
            }
        }
        let _ = responder.respond(()).await;
    }

    async fn query_supported_rate(
        &mut self,
        _request: Request<fclock::clock::QuerySupportedRate>,
        responder: Responder<fclock::clock::QuerySupportedRate>,
    ) {
        let _ = responder.respond_err(zx::Status::NOT_SUPPORTED).await;
    }

    async fn get_rate(&mut self, responder: Responder<fclock::clock::GetRate>) {
        let result = {
            let mut state = self.state.lock();
            match state.get_rate_error.take() {
                Some(status) => Err(status),
                None => Ok(fclock::natural::ClockGetRateResponse { hz: state.rate }),
            }
        };
        let _ = responder.respond_with(result).await;
    }

    async fn set_input(
        &mut self,
        _request: Request<fclock::clock::SetInput>,
        responder: Responder<fclock::clock::SetInput>,
    ) {
        let _ = responder.respond_err(zx::Status::NOT_SUPPORTED).await;
    }

    async fn get_num_inputs(&mut self, responder: Responder<fclock::clock::GetNumInputs>) {
        let _ = responder.respond_err(zx::Status::NOT_SUPPORTED).await;
    }

    async fn get_input(&mut self, responder: Responder<fclock::clock::GetInput>) {
        let _ = responder.respond_err(zx::Status::NOT_SUPPORTED).await;
    }

    async fn get_properties(&mut self, responder: Responder<fclock::clock::GetProperties>) {
        let _ = responder
            .respond(fclock::natural::ClockGetPropertiesResponse {
                id: 0,
                name: "clock".to_string(),
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    async fn ref_counting_and_counters() {
        let scope = fasync::Scope::new_with_name("test");
        let clock = FakeClock::new();
        let client = clock.connect(&scope.to_handle());

        assert!(!clock.enabled());
        assert_eq!(clock.ref_count(), 0);
        assert!(!client.is_enabled().await.unwrap().unwrap().enabled);

        client.enable().await.unwrap().unwrap();
        client.enable().await.unwrap().unwrap();
        assert!(clock.enabled());
        assert_eq!(clock.ref_count(), 2);
        assert_eq!(clock.enable_calls(), 2);
        assert!(client.is_enabled().await.unwrap().unwrap().enabled);

        client.disable().await.unwrap().unwrap();
        assert!(clock.enabled());
        assert_eq!(clock.ref_count(), 1);
        assert_eq!(clock.disable_calls(), 1);

        client.disable().await.unwrap().unwrap();
        assert!(!clock.enabled());
        assert_eq!(clock.ref_count(), 0);
        assert_eq!(clock.disable_calls(), 2);

        assert_eq!(client.disable().await.unwrap(), Err(zx::Status::BAD_STATE));
        assert!(!clock.enabled());
        assert_eq!(clock.ref_count(), 0);
        assert_eq!(clock.disable_calls(), 3);
    }

    #[fuchsia::test]
    async fn error_injection_keeps_reference_on_failed_disable() {
        let scope = fasync::Scope::new_with_name("test");
        let clock = FakeClock::new();
        let client = clock.connect(&scope.to_handle());

        clock.fail_next_enable(zx::Status::IO);
        assert_eq!(client.enable().await.unwrap(), Err(zx::Status::IO));
        assert_eq!(clock.ref_count(), 0);
        assert_eq!(clock.enable_calls(), 1);

        clock.set_enable_error(Some(zx::Status::TIMED_OUT));
        assert_eq!(client.enable().await.unwrap(), Err(zx::Status::TIMED_OUT));
        assert_eq!(client.enable().await.unwrap(), Err(zx::Status::TIMED_OUT));
        assert_eq!(clock.ref_count(), 0);
        assert_eq!(clock.enable_calls(), 3);

        clock.set_enable_error(None);
        client.enable().await.unwrap().unwrap();
        assert_eq!(clock.ref_count(), 1);
        assert_eq!(clock.enable_calls(), 4);

        clock.set_disable_error(Some(zx::Status::TIMED_OUT));
        assert_eq!(client.disable().await.unwrap(), Err(zx::Status::TIMED_OUT));
        assert_eq!(clock.ref_count(), 1);
        assert_eq!(clock.disable_calls(), 1);

        clock.set_disable_error(None);
        clock.fail_next_disable(zx::Status::BAD_STATE);
        assert_eq!(client.disable().await.unwrap(), Err(zx::Status::BAD_STATE));
        assert_eq!(clock.ref_count(), 1);

        client.disable().await.unwrap().unwrap();
        assert_eq!(clock.ref_count(), 0);
    }

    #[fuchsia::test]
    async fn rate_locking_and_get_rate_errors() {
        let scope = fasync::Scope::new_with_name("test");
        let clock = FakeClock::new();
        clock.set_rate(200_000_000);
        let client = clock.connect(&scope.to_handle());

        assert_eq!(client.get_rate().await.unwrap().unwrap().hz, 200_000_000);

        clock.set_rate_locked(true);
        client.set_rate(100_000_000).await.unwrap().unwrap();
        assert_eq!(clock.rate(), 200_000_000);

        clock.set_rate_locked(false);
        client.set_rate(100_000_000).await.unwrap().unwrap();
        assert_eq!(clock.rate(), 100_000_000);

        clock.fail_next_get_rate(zx::Status::IO);
        assert_eq!(client.get_rate().await.unwrap(), Err(zx::Status::IO));
        assert_eq!(client.get_rate().await.unwrap().unwrap().hz, 100_000_000);

        clock.set_get_rate_error(Some(zx::Status::UNAVAILABLE));
        assert_eq!(client.get_rate().await.unwrap(), Err(zx::Status::UNAVAILABLE));
        clock.set_get_rate_error(None);
        assert_eq!(client.get_rate().await.unwrap().unwrap().hz, 100_000_000);
    }
}
