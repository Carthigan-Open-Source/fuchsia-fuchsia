// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::ffi::CStr;
use core::ptr::{NonNull, null};
use libasync::{AsAsyncDispatcherRef, AsyncDispatcher, DispatcherSignalExt, DispatcherTimerExt};
use zx::sys::zx_handle_t;

/// Creates a trace provider service that enables traces created by a process
/// to be collected by the system trace manager.
///
/// Typically applications would call this method once, early in their main
/// function to enable them to be eligible to produce traces.
///
/// It is safe but unnecessary to call this function more than once.
pub fn trace_provider_create_with_fdio() {
    unsafe {
        sys::trace_provider_create_with_fdio_rust();
    }
}

pub fn trace_provider_create_with_service(to_service_h: zx_handle_t) {
    unsafe {
        sys::trace_provider_create_with_service_rust(to_service_h);
    }
}

/// Wait for trace provider initialization to acknowledge already-running traces before returning.
///
/// If the current thread is expected to initialize the provider then this should only be called
/// after doing so to avoid a deadlock.
pub fn trace_provider_wait_for_init() {
    unsafe {
        sys::trace_provider_wait_for_init();
    }
}

/// Use this object to start and run a trace provider under an existing [`libasync`] dispatcher
/// handle.
///
/// For `#[fuchsia::main]` async components, prefer `#[fuchsia::main(tracing = true)]` (or
/// `#[fuchsia::main(tracing_wait_for_init = true)]`), which sets up a
/// [`libasync_scope_dispatcher::ScopeDispatcher`], registers the trace provider, and cleanly shuts
/// down the dispatcher when `main` completes:
///
/// ```no_run
/// #[fuchsia::main(tracing = true)]
/// async fn main() {
///     // run your program here...
/// }
/// ```
///
/// When managing a [`libasync`] dispatcher directly (e.g. with a custom executor), create a
/// `ScopeDispatcher` and make sure that `TraceProvider` is dropped before the dispatcher shuts
/// down:
///
/// ```no_run
/// let scope_dispatcher = libasync_scope_dispatcher::ScopeDispatcher::new();
/// let trace_provider =
///     fuchsia_trace_provider::TraceProvider::new_with_fdio(&scope_dispatcher, None);
///
/// // run your program here...
///
/// drop(trace_provider);
/// scope_dispatcher.shutdown().await;
/// ```
pub struct TraceProvider {
    trace_provider: NonNull<core::ffi::c_void>,
    // Kept here to ensure that the dispatcher object is kept alive for memory safety reasons.
    dispatcher: AsyncDispatcher,
}

const TRACE_STOPPED: core::ffi::c_int = 0;
const INIT_WAIT_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

struct TraceObserverGuard(zx::Event);

impl TraceObserverGuard {
    fn new() -> Self {
        let event = zx::Event::create();
        // SAFETY: `event` is a valid open handle owned by `Self` and is unregistered in `Drop`
        // before being closed.
        unsafe { sys::trace_register_observer(event.raw_handle()) };
        Self(event)
    }
}

impl Drop for TraceObserverGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was registered in `Self::new()` and is still open. Unregistering also
        // clears `awaiting_update_after_start` in `trace-engine` and notifies the engine if this
        // observer was signaled before drop.
        unsafe { sys::trace_unregister_observer(self.0.raw_handle()) };
    }
}

async fn wait_for_trace_start(
    dispatcher: &AsyncDispatcher,
    event: &zx::Event,
    timeout_duration: zx::MonotonicDuration,
) {
    // SAFETY: `trace_state()` is thread-safe and lock-free.
    if unsafe { sys::trace_state() } != TRACE_STOPPED {
        return;
    }
    let on_signal = core::pin::pin!(dispatcher.on_signals(event, zx::Signals::EVENT_SIGNALED));
    let deadline = zx::MonotonicInstant::from_nanos(dispatcher.now()) + timeout_duration;
    let timeout = core::pin::pin!(dispatcher.after_deadline(deadline));
    let _ = futures::future::select(on_signal, timeout).await;
}

impl TraceProvider {
    pub fn new_with_fdio(
        dispatcher: &impl AsAsyncDispatcherRef,
        name: Option<&CStr>,
    ) -> Option<Self> {
        let dispatcher = AsyncDispatcher::new(dispatcher);
        // SAFETY: `dispatcher` is kept alive by the `AsyncDispatcher` stored in `Self`, and
        // `name` is null or a valid NUL-terminated C string copied before the call returns.
        let trace_provider = NonNull::new(unsafe {
            sys::trace_provider_create_with_name_fdio(
                dispatcher.as_ptr().as_ptr(),
                name.map_or(null(), CStr::as_ptr),
            )
        })?;
        Some(Self { trace_provider, dispatcher })
    }

    async fn new_wait_for_init_with(
        dispatcher: &impl AsAsyncDispatcherRef,
        create: impl FnOnce(
            *const libasync_sys::async_dispatcher_t,
            *mut bool,
        ) -> *mut core::ffi::c_void,
    ) -> Option<Self> {
        let observer = TraceObserverGuard::new();
        let dispatcher = AsyncDispatcher::new(dispatcher);
        let mut already_started = false;
        let trace_provider =
            NonNull::new(create(dispatcher.as_ptr().as_ptr(), &mut already_started))?;
        let provider = Self { trace_provider, dispatcher };
        if already_started {
            wait_for_trace_start(&provider.dispatcher, &observer.0, INIT_WAIT_TIMEOUT).await;
        }
        drop(observer);
        Some(provider)
    }

    /// Creates a trace provider using fdio, registers it synchronously with `trace_manager`, and
    /// if a trace session is already active, asynchronously waits for the trace engine to start
    /// on `dispatcher` before returning.
    ///
    /// Use this when startup trace events must not race with an already-running trace session.
    pub async fn new_with_fdio_wait_for_init(
        dispatcher: &impl AsAsyncDispatcherRef,
        name: Option<&CStr>,
    ) -> Option<Self> {
        Self::new_wait_for_init_with(dispatcher, |dispatcher, already_started| {
            // SAFETY: `dispatcher` is kept alive by the `AsyncDispatcher` stored in `Self`, `name`
            // is null or a valid NUL-terminated C string copied before the call returns, and
            // `already_started` is a valid mutable pointer for the duration of the call.
            unsafe {
                sys::trace_provider_create_synchronously_with_fdio(
                    dispatcher,
                    name.map_or(null(), CStr::as_ptr),
                    already_started,
                )
            }
        })
        .await
    }
}

impl Drop for TraceProvider {
    fn drop(&mut self) {
        unsafe { sys::trace_provider_destroy(self.trace_provider.as_ptr()) }
    }
}

mod sys {
    // From librust-trace-provider.so
    unsafe extern "C" {
        // See the C++ documentation for these functions in trace_provider.cc
        pub(super) fn trace_provider_create_with_fdio_rust();
        pub(super) fn trace_provider_create_with_service_rust(to_service_h: zx::sys::zx_handle_t);
        pub(super) fn trace_provider_wait_for_init();

        // These are directly imported from libtrace-provider-so.so / libtrace-provider.
        pub(super) fn trace_provider_create_with_name_fdio(
            dispatcher: *const libasync_sys::async_dispatcher_t,
            name: *const core::ffi::c_char,
        ) -> *mut core::ffi::c_void;
        #[cfg(test)]
        pub(super) fn trace_provider_create_synchronously(
            to_service_h: zx::sys::zx_handle_t,
            dispatcher: *const libasync_sys::async_dispatcher_t,
            name: *const core::ffi::c_char,
            out_already_started: *mut bool,
        ) -> *mut core::ffi::c_void;
        pub(super) fn trace_provider_create_synchronously_with_fdio(
            dispatcher: *const libasync_sys::async_dispatcher_t,
            name: *const core::ffi::c_char,
            out_already_started: *mut bool,
        ) -> *mut core::ffi::c_void;
        pub(super) fn trace_provider_destroy(trace_provider: *const core::ffi::c_void);

        // From libtrace-engine.so
        pub(super) fn trace_state() -> core::ffi::c_int;
        pub(super) fn trace_register_observer(event: zx::sys::zx_handle_t) -> zx::sys::zx_status_t;
        pub(super) fn trace_unregister_observer(
            event: zx::sys::zx_handle_t,
        ) -> zx::sys::zx_status_t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::task::Poll;
    use fidl::endpoints::{Proxy, create_endpoints};
    use fidl_fuchsia_tracing::{BufferDisposition, BufferingMode};
    use fidl_fuchsia_tracing_provider::{
        ProviderConfigV2, RegistryMarker, RegistryRequest, StartOptions,
    };
    use futures::StreamExt;
    use futures::channel::oneshot;
    use libasync_scope_dispatcher::ScopeDispatcher;
    use std::sync::Mutex;

    // `trace-engine` state is process-global; serialize tests that mutate or assert on
    // `trace_state()`.
    static TRACE_ENGINE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[fuchsia::test]
    async fn new_with_fdio_none_and_named() {
        let scope_dispatcher = ScopeDispatcher::new();
        let provider_unnamed = TraceProvider::new_with_fdio(&scope_dispatcher, None);
        drop(provider_unnamed);
        let provider_named =
            TraceProvider::new_with_fdio(&scope_dispatcher, Some(c"trace-provider-test"));
        drop(provider_named);
        scope_dispatcher.shutdown().await;
    }

    #[fuchsia::test]
    async fn new_with_fdio_wait_for_init_without_registry_returns_none() {
        // This unit test component does not have `fuchsia.tracing.provider.Registry` routed, so
        // synchronous registration returns `None`.
        let scope_dispatcher = ScopeDispatcher::new();
        let provider_unnamed =
            TraceProvider::new_with_fdio_wait_for_init(&scope_dispatcher, None).await;
        assert!(provider_unnamed.is_none());
        let provider_named = TraceProvider::new_with_fdio_wait_for_init(
            &scope_dispatcher,
            Some(c"trace-provider-test"),
        )
        .await;
        assert!(provider_named.is_none());
        scope_dispatcher.shutdown().await;
    }

    #[test]
    fn wait_for_init_with_fake_registry_not_started() {
        let _engine_guard = TRACE_ENGINE_TEST_LOCK.lock().unwrap();
        let (client_end, server_end) = create_endpoints::<RegistryMarker>();

        let server_thread = std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                let Some(Ok(RegistryRequest::RegisterV2Synchronously {
                    provider,
                    pid: _,
                    name,
                    responder,
                })) = stream.next().await
                else {
                    panic!("expected RegisterV2Synchronously request");
                };
                assert_eq!(name, "trace-provider-test");
                responder.send(Ok(false)).unwrap();

                let provider_proxy = provider.into_proxy();
                provider_proxy.on_closed().await.unwrap();
            });
        });

        let mut executor = fuchsia_async::LocalExecutor::default();
        executor.run_singlethreaded(async move {
            let scope_dispatcher = ScopeDispatcher::new();
            let provider = TraceProvider::new_wait_for_init_with(
                &scope_dispatcher,
                |dispatcher, already_started| {
                    // SAFETY: `client_end` transfers channel ownership to
                    // `trace_provider_create_synchronously`, `dispatcher` stays alive via
                    // `AsyncDispatcher`, and `already_started` is valid for the call.
                    unsafe {
                        sys::trace_provider_create_synchronously(
                            client_end.into_channel().into_raw(),
                            dispatcher,
                            c"trace-provider-test".as_ptr(),
                            already_started,
                        )
                    }
                },
            )
            .await;
            assert!(provider.is_some());
            drop(provider);
            scope_dispatcher.shutdown().await;
        });

        server_thread.join().unwrap();
    }

    #[test]
    fn wait_for_init_with_fake_registry_already_started() {
        let _engine_guard = TRACE_ENGINE_TEST_LOCK.lock().unwrap();
        let (client_end, server_end) = create_endpoints::<RegistryMarker>();
        let (terminate_tx, terminate_rx) = oneshot::channel::<()>();
        let (terminated_tx, terminated_rx) = oneshot::channel::<()>();

        let server_thread = std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                let Some(Ok(RegistryRequest::RegisterV2Synchronously {
                    provider,
                    pid: _,
                    name,
                    responder,
                })) = stream.next().await
                else {
                    panic!("expected RegisterV2Synchronously request");
                };
                assert_eq!(name, "trace-provider-started-test");
                responder.send(Ok(true)).unwrap();

                let provider_proxy = provider.into_proxy();
                let vmo = zx::Vmo::create(4096 * 4).unwrap();
                provider_proxy
                    .initialize(ProviderConfigV2 {
                        buffering_mode: Some(BufferingMode::Oneshot),
                        buffer: Some(vmo),
                        categories: Some(vec![]),
                        ..Default::default()
                    })
                    .unwrap();
                provider_proxy
                    .start(&StartOptions {
                        buffer_disposition: BufferDisposition::ClearEntire,
                        additional_categories: vec![],
                    })
                    .await
                    .unwrap();

                // Wait until the test verifies tracing started before terminating the session.
                terminate_rx.await.unwrap();
                provider_proxy.terminate().await.unwrap();
                terminated_tx.send(()).unwrap();

                // Verify `TraceProvider::drop` closes the provider channel.
                provider_proxy.on_closed().await.unwrap();
            });
        });

        let mut executor = fuchsia_async::LocalExecutor::default();
        executor.run_singlethreaded(async move {
            let scope_dispatcher = ScopeDispatcher::new();
            let provider = TraceProvider::new_wait_for_init_with(
                &scope_dispatcher,
                |dispatcher, already_started| {
                    // SAFETY: `client_end` transfers channel ownership to
                    // `trace_provider_create_synchronously`, `dispatcher` stays alive via
                    // `AsyncDispatcher`, and `already_started` is valid for the call.
                    unsafe {
                        sys::trace_provider_create_synchronously(
                            client_end.into_channel().into_raw(),
                            dispatcher,
                            c"trace-provider-started-test".as_ptr(),
                            already_started,
                        )
                    }
                },
            )
            .await;
            assert!(provider.is_some());
            // SAFETY: `trace_state()` is thread-safe and lock-free.
            assert_ne!(unsafe { sys::trace_state() }, TRACE_STOPPED);

            terminate_tx.send(()).unwrap();
            terminated_rx.await.unwrap();
            // SAFETY: `trace_state()` is thread-safe and lock-free.
            assert_eq!(unsafe { sys::trace_state() }, TRACE_STOPPED);

            drop(provider);
            scope_dispatcher.shutdown().await;
        });

        server_thread.join().unwrap();
    }

    #[test]
    fn wait_for_trace_start_resolves_on_signal() {
        let _engine_guard = TRACE_ENGINE_TEST_LOCK.lock().unwrap();
        let mut executor = fuchsia_async::TestExecutor::new_with_fake_time();
        let scope_dispatcher = ScopeDispatcher::new_on_executor(executor.global_handle().clone());
        let dispatcher = AsyncDispatcher::new(&scope_dispatcher);
        let event = zx::Event::create();

        let mut fut = core::pin::pin!(wait_for_trace_start(
            &dispatcher,
            &event,
            zx::MonotonicDuration::INFINITE,
        ));
        assert_eq!(executor.run_until_stalled(&mut fut), Poll::Pending);

        event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED).unwrap();
        assert_eq!(executor.run_until_stalled(&mut fut), Poll::Ready(()));

        assert_eq!(executor.run_until_stalled(&mut scope_dispatcher.shutdown()), Poll::Ready(()));
    }

    #[test]
    fn wait_for_trace_start_resolves_on_timeout() {
        let _engine_guard = TRACE_ENGINE_TEST_LOCK.lock().unwrap();
        let mut executor = fuchsia_async::TestExecutor::new_with_fake_time();
        let start = fuchsia_async::MonotonicInstant::from_nanos(1_000);
        executor.set_fake_time(start);
        let scope_dispatcher = ScopeDispatcher::new_on_executor(executor.global_handle().clone());
        let dispatcher = AsyncDispatcher::new(&scope_dispatcher);
        let event = zx::Event::create();

        let timeout = zx::MonotonicDuration::from_seconds(5);
        let mut fut = core::pin::pin!(wait_for_trace_start(&dispatcher, &event, timeout));
        assert_eq!(executor.run_until_stalled(&mut fut), Poll::Pending);

        executor.set_fake_time(start + timeout);
        assert_eq!(executor.run_until_stalled(&mut fut), Poll::Ready(()));

        assert_eq!(executor.run_until_stalled(&mut scope_dispatcher.shutdown()), Poll::Ready(()));
    }
}
