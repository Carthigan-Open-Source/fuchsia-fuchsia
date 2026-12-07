// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::{ControlHandle, ServerEnd, SynchronousProxy};
use fidl_fuchsia_ldsvc as fldsvc;
use fuchsia_sync::Mutex;
use futures::{TryFutureExt, TryStreamExt};
use std::collections::BTreeMap;
use std::ffi::{c_int, c_void};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use zx::Status;

unsafe extern "C" {
    fn dl_set_loader_service(new_svc: zx::sys::zx_handle_t) -> zx::sys::zx_handle_t;
    fn dlopen_vmo_vmar(
        vmo: zx::sys::zx_handle_t,
        vmar: zx::sys::zx_handle_t,
        flag: c_int,
    ) -> *mut c_void;
}

#[derive(Debug)]
pub(crate) struct Library {
    pub(crate) ptr: NonNull<c_void>,
}
/// SAFETY: This pointer is an internal detail of the libc and libc guarantees it's safe to send
/// across threads. Eg, it's not necessary to close it on the same thread it was dlopen'd.
unsafe impl Send for Library {}

impl Library {
    fn try_load(vmo: zx::Vmo, vmar: &Option<zx::Vmar>) -> Result<Self, Status> {
        // SAFETY: By checking it's not null and placing in the Library wrapper, we ensure it's a
        // valid pointer and we will close it after it's no longer used.
        let library = unsafe {
            dlopen_vmo_vmar(
                vmo.into_raw(),
                vmar.as_ref()
                    .map(|h| h.raw_handle())
                    .unwrap_or_else(|| fuchsia_runtime::vmar_root_self().raw_handle()),
                libc::RTLD_NOW,
            )
        };
        if library.is_null() {
            log::error!("Failed to dlopen driver");
        }
        Ok(Library { ptr: NonNull::new(library).ok_or(Status::INTERNAL)? })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: It's necessary to close a library after creating it.
        unsafe { libc::dlclose(self.ptr.as_ptr()) };
    }
}

pub(crate) struct LoaderService {
    /// Protects us to ensure only a single LoaderService is ever installed at a time.
    lock: futures::lock::Mutex<()>,
}

static LOADER_SERVICE: LazyLock<LoaderService> =
    LazyLock::new(|| LoaderService { lock: futures::lock::Mutex::new(()) });

impl LoaderService {
    pub(crate) async fn install(overrides: BTreeMap<String, zx::Vmo>) -> Loader {
        Loader::install(LOADER_SERVICE.lock.lock().await, overrides)
    }

    pub(crate) async fn try_load(vmo: zx::Vmo, vmar: &Option<zx::Vmar>) -> Result<Library, Status> {
        LOADER_SERVICE.lock.lock().await;
        Library::try_load(vmo, vmar)
    }
}

struct LoaderServer {
    scope: fuchsia_async::ScopeHandle,
    overrides: BTreeMap<String, zx::Vmo>,
    old_loader: Arc<Mutex<Option<fldsvc::LoaderSynchronousProxy>>>,
}

impl LoaderServer {
    fn load_object(&self, object_name: &str) -> Result<zx::Vmo, Status> {
        if let Some(vmo) = self.overrides.get(object_name) {
            Ok(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?)
        } else if let Some(old_loader) = self.old_loader.lock().as_ref() {
            match old_loader.load_object(object_name, zx::MonotonicInstant::INFINITE) {
                Ok((status, vmo)) => {
                    Status::ok(status)?;
                    Ok(vmo.ok_or(Status::INTERNAL)?)
                }
                Err(fidl::Error::ClientCall(status)) => Err(status),
                Err(_) => Err(Status::INTERNAL),
            }
        } else {
            Err(Status::INTERNAL)
        }
    }

    fn run_loader(self: &Rc<Self>, request: ServerEnd<fldsvc::LoaderMarker>) {
        self.scope.spawn_local(
            Rc::clone(self)
                .serve_stream(request)
                .unwrap_or_else(|e| log::warn!("Failed to serve loader service with error {e}")),
        );
    }

    async fn serve_stream(
        self: Rc<Self>,
        request: ServerEnd<fldsvc::LoaderMarker>,
    ) -> Result<(), fidl::Error> {
        let mut stream = request.into_stream();
        while let Some(req) = stream.try_next().await? {
            match req {
                fldsvc::LoaderRequest::Done { control_handle } => {
                    control_handle.shutdown();
                }
                fldsvc::LoaderRequest::LoadObject { object_name, responder } => {
                    let _ = match self.load_object(&object_name) {
                        Ok(vmo) => responder.send(zx::sys::ZX_OK, Some(vmo)),
                        Err(e) => responder.send(e.into_raw(), None),
                    };
                }
                fldsvc::LoaderRequest::Config { config, responder } => {
                    let response = match self.old_loader.lock().as_ref() {
                        Some(old_loader) => {
                            match old_loader.config(&config, zx::MonotonicInstant::INFINITE) {
                                Ok(response) => response,
                                Err(fidl::Error::ClientCall(status)) => status.into_raw(),
                                Err(_) => zx::sys::ZX_ERR_INTERNAL,
                            }
                        }
                        None => zx::sys::ZX_ERR_INTERNAL,
                    };
                    responder.send(response)?;
                }
                fldsvc::LoaderRequest::Clone { loader, responder } => {
                    self.run_loader(loader);
                    responder.send(zx::sys::ZX_OK)?;
                }
            };
        }
        Ok(())
    }
}

pub(crate) struct Loader {
    _lock_guard: futures::lock::MutexGuard<'static, ()>,
    old_loader: Arc<Mutex<Option<fldsvc::LoaderSynchronousProxy>>>,
}

impl Loader {
    fn install(
        lock_guard: futures::lock::MutexGuard<'static, ()>,
        overrides: BTreeMap<String, zx::Vmo>,
    ) -> Self {
        let (client_end, server_end) = fidl::endpoints::create_endpoints::<fldsvc::LoaderMarker>();
        let old_loader = Arc::new(Mutex::new(None));
        let old_loader_for_thread = Arc::clone(&old_loader);

        // Serve the temporary `fuchsia.ldsvc/Loader` on a dedicated detached thread spawned
        // *before* installing `client_end`. `dlopen` acquires libc's thread-creation write lock
        // while issuing synchronous `LoadObject` RPCs; serving the loader on a single-threaded
        // executor that also spawns threads (e.g. via `fuchsia_async::unblock`) can ABBA deadlock
        // on that lock. This dedicated thread never spawns threads; once `Drop` restores the
        // previous loader and drops `client_end`, the primary stream closes and dropping `scope`
        // aborts any cloned tasks so the thread exits.
        std::thread::Builder::new()
            .name("driver-host-loader".to_string())
            .spawn(move || {
                let mut exec = fuchsia_async::LocalExecutor::default();
                exec.run_singlethreaded(async move {
                    let scope = fuchsia_async::Scope::new();
                    let server = Rc::new(LoaderServer {
                        scope: scope.to_handle(),
                        overrides,
                        old_loader: old_loader_for_thread,
                    });
                    server
                        .serve_stream(server_end)
                        .unwrap_or_else(|e| {
                            log::warn!("Failed to serve loader service with error {e}")
                        })
                        .await;
                });
            })
            .expect("spawn driver-host loader thread");

        // Hold `old_loader.lock()` across `dl_set_loader_service` so any `LoadObject`/`Config`
        // request arriving immediately after installation waits until `prev_loader` is stored.
        {
            let mut old_loader_guard = old_loader.lock();
            // SAFETY: `_lock_guard` ensures we are the only code modifying the loader service in
            // driver_host. We always re-install the original one in `Drop`, so there is always a
            // valid loader service installed.
            let prev_loader = unsafe {
                zx::NullableHandle::from_raw(dl_set_loader_service(
                    client_end.into_channel().into_raw(),
                ))
            };
            *old_loader_guard =
                Some(fldsvc::LoaderSynchronousProxy::from_channel(prev_loader.into()));
        }

        Self { _lock_guard: lock_guard, old_loader }
    }

    pub(crate) fn try_load(
        &self,
        vmo: zx::Vmo,
        vmar: &Option<zx::Vmar>,
    ) -> Result<Library, Status> {
        Library::try_load(vmo, vmar)
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        // Release the `old_loader` lock before calling `dl_set_loader_service` (which acquires
        // musl's `_dl_wrlock()`) to avoid an ABBA deadlock if another thread is mid-`dlopen`.
        let old_loader = self.old_loader.lock().take();
        if let Some(old_loader) = old_loader {
            // SAFETY: Re-install the original loader service before releasing `_lock_guard`.
            // Dropping the returned `client_end` closes the peer of `server_end`, causing the
            // detached loader thread to exit once the primary stream finishes.
            let _ = unsafe {
                zx::NullableHandle::from_raw(dl_set_loader_service(
                    old_loader.into_channel().into_raw(),
                ))
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::oneshot;

    #[fuchsia::test]
    async fn loader_service_install() {
        let loader = LoaderService::install(BTreeMap::new()).await;
        drop(loader);
        let _loader2 = LoaderService::install(BTreeMap::new()).await;
    }

    // Uses a synchronous `#[fuchsia::test]` with a fresh `LocalExecutor` per iteration so each
    // iteration starts with an empty `BlockingPool` and exercises `spawn_worker()` concurrently
    // with `dlopen` (regression test for b/593064869).
    #[fuchsia::test]
    fn loader_service_no_deadlock_with_unblock_dlopen() {
        const ITERATIONS: usize = 100;
        for _ in 0..ITERATIONS {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async {
                let overrides = BTreeMap::from([(
                    "nonexistent_repro.so".to_string(),
                    zx::Vmo::create(0).expect("create empty vmo"),
                )]);
                let _loader = LoaderService::install(overrides).await;

                let (ready_tx, ready_rx) = oneshot::channel();
                let first = fuchsia_async::unblock(move || {
                    let _ = ready_tx.send(());
                    std::thread::yield_now();
                });
                ready_rx.await.expect("first unblock signaled");

                let lib = fuchsia_async::unblock(|| {
                    // SAFETY: Passing a valid NUL-terminated library name triggers a
                    // synchronous `LoadObject` RPC against the installed loader service while
                    // libc holds its thread-creation write lock.
                    unsafe {
                        libc::dlopen(c"nonexistent_repro.so".as_ptr(), libc::RTLD_NOW) as usize
                    }
                })
                .await;
                assert_eq!(lib, 0);
                first.await;
            });
        }
    }

    #[fuchsia::test]
    async fn loader_service_forwarded_dlopen_concurrent_with_drop() {
        const ITERATIONS: usize = 50;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let dlopen_thread = std::thread::spawn(move || {
            while !stop_for_thread.load(std::sync::atomic::Ordering::Relaxed) {
                // SAFETY: Passing a valid NUL-terminated library name not present in `overrides`
                // exercises forwarding via `old_loader` concurrently with `Loader::drop`.
                let lib = unsafe {
                    libc::dlopen(c"nonexistent_forwarded.so".as_ptr(), libc::RTLD_NOW) as usize
                };
                assert_eq!(lib, 0);
            }
        });
        for _ in 0..ITERATIONS {
            let overrides = BTreeMap::from([(
                "other_override.so".to_string(),
                zx::Vmo::create(0).expect("create empty vmo"),
            )]);
            let loader = LoaderService::install(overrides).await;
            std::thread::yield_now();
            drop(loader);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        dlopen_thread.join().expect("dlopen thread joined");
    }
}
