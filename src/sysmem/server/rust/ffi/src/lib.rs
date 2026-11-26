// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! C ABI wrapper exposing an in-process Rust `sysmem_server::SysmemServer` instance for C++
//! test harnesses (such as `//src/graphics/display/lib/fake-display-stack`).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc as std_mpsc;
use std::{fmt, thread};

use fidl::endpoints::ServerEnd;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use futures::StreamExt as _;
use futures::channel::mpsc as futures_mpsc;
use sysmem_server::{CreateArgs, SysmemServer};

enum Command {
    ConnectAllocator2 {
        server_end: ServerEnd<fsysmem2::AllocatorMarker>,
        done: std_mpsc::SyncSender<zx::sys::zx_status_t>,
    },
    Shutdown,
}

/// Opaque C-ABI handle owning the background thread running a `LocalExecutor` with a single
/// `SysmemServer` instance.
pub struct SysmemRustServer {
    tx: futures_mpsc::UnboundedSender<Command>,
    thread: Option<thread::JoinHandle<()>>,
}

impl fmt::Debug for SysmemRustServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SysmemRustServer").finish_non_exhaustive()
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SysmemRustServer>();
};

/// Starts an in-process Rust sysmem server on a dedicated background thread and blocks until
/// initialization finishes.
///
/// # Safety
///
/// - `out_server` may be null, in which case `ZX_ERR_INVALID_ARGS` is returned.
/// - If `out_server` is non-null, it must be a valid, aligned, writable pointer to a
///   `*mut SysmemRustServer`. `*out_server` is initialized to null before initialization begins,
///   and set to a live server pointer on `ZX_OK` that must eventually be passed to
///   `sysmem_rust_server_destroy`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sysmem_rust_server_create(
    out_server: *mut *mut SysmemRustServer,
) -> zx::sys::zx_status_t {
    catch_unwind(AssertUnwindSafe(|| {
        if out_server.is_null() {
            return zx::sys::ZX_ERR_INVALID_ARGS;
        }
        // SAFETY: Caller guarantees non-null `out_server` is a valid, aligned, writable pointer.
        unsafe {
            *out_server = std::ptr::null_mut();
        }

        let (cmd_tx, mut cmd_rx) = futures_mpsc::unbounded::<Command>();
        let (init_tx, init_rx) = std_mpsc::sync_channel::<Result<(), zx::Status>>(1);

        let thread =
            match thread::Builder::new().name("SysmemRustServer".to_string()).spawn(move || {
                let mut executor = fasync::LocalExecutor::default();
                executor.run_singlethreaded(async move {
                    let server = match SysmemServer::create(CreateArgs::default()) {
                        Ok(s) => {
                            let _ = init_tx.send(Ok(()));
                            s
                        }
                        Err(status) => {
                            let _ = init_tx.send(Err(status));
                            return;
                        }
                    };

                    while let Some(cmd) = cmd_rx.next().await {
                        match cmd {
                            Command::ConnectAllocator2 { server_end, done } => {
                                server.connect_allocator_v2(server_end);
                                let _ = done.send(zx::sys::ZX_OK);
                            }
                            Command::Shutdown => break,
                        }
                    }

                    // Tear down all server tasks and allocators deterministically on the executor
                    // thread before exiting so no background tasks outlive `LocalExecutor`.
                    server.shutdown();
                });
            }) {
                Ok(handle) => handle,
                Err(_) => return zx::sys::ZX_ERR_NO_RESOURCES,
            };

        match init_rx.recv() {
            Ok(Ok(())) => {
                let boxed = Box::new(SysmemRustServer { tx: cmd_tx, thread: Some(thread) });
                // SAFETY: Validated non-null above; caller guarantees `out_server` is writable.
                unsafe {
                    *out_server = Box::into_raw(boxed);
                }
                zx::sys::ZX_OK
            }
            Ok(Err(status)) => {
                let _ = thread.join();
                status.into_raw()
            }
            Err(_) => {
                let _ = thread.join();
                zx::sys::ZX_ERR_INTERNAL
            }
        }
    }))
    .unwrap_or(zx::sys::ZX_ERR_INTERNAL)
}

/// Binds `allocator_server_end` (`fuchsia.sysmem2.Allocator` server end) to `server`.
///
/// # Safety
///
/// - `server` may be null, in which case `allocator_server_end` is consumed (closed if valid) and
///   `ZX_ERR_INVALID_ARGS` is returned.
/// - If `server` is non-null, it must be a live pointer returned by `sysmem_rust_server_create`
///   that has not been passed to `sysmem_rust_server_destroy`, and must remain live (not
///   concurrently destroyed) for the duration of this call. Concurrent calls to
///   `sysmem_rust_server_connect_allocator2` on the same live `server` are safe.
/// - `allocator_server_end` must be a valid `ZX_OBJ_TYPE_CHANNEL` handle whose ownership is
///   transferred to this function, or `ZX_HANDLE_INVALID` (which returns `ZX_ERR_BAD_HANDLE`).
///   Passing a valid non-channel handle closes it and returns `ZX_ERR_WRONG_TYPE`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sysmem_rust_server_connect_allocator2(
    server: *mut SysmemRustServer,
    allocator_server_end: zx::sys::zx_handle_t,
) -> zx::sys::zx_status_t {
    // SAFETY: Caller transfers ownership of `allocator_server_end` (or passes
    // `ZX_HANDLE_INVALID`). Take ownership before validating `server` or entering `catch_unwind`
    // so the handle is always closed on error or panic.
    let raw_handle = unsafe { zx::NullableHandle::from_raw(allocator_server_end) };
    catch_unwind(AssertUnwindSafe(move || {
        if server.is_null() {
            return zx::sys::ZX_ERR_INVALID_ARGS;
        }
        if raw_handle.is_invalid() {
            return zx::sys::ZX_ERR_BAD_HANDLE;
        }
        match raw_handle.basic_info() {
            Ok(info) if info.object_type == zx::ObjectType::CHANNEL => {}
            Ok(_) => return zx::sys::ZX_ERR_WRONG_TYPE,
            Err(status) => return status.into_raw(),
        }
        let channel = zx::Channel::from(raw_handle);
        // SAFETY: Caller guarantees `server` is a valid live pointer from
        // `sysmem_rust_server_create` and `UnboundedSender::unbounded_send` is thread-safe
        // (`Sync`), so shared `&SysmemRustServer` access across threads is sound.
        let server_ref = unsafe { &*server };
        let (done_tx, done_rx) = std_mpsc::sync_channel::<zx::sys::zx_status_t>(1);
        let server_end = ServerEnd::<fsysmem2::AllocatorMarker>::new(channel);
        if server_ref
            .tx
            .unbounded_send(Command::ConnectAllocator2 { server_end, done: done_tx })
            .is_err()
        {
            return zx::sys::ZX_ERR_PEER_CLOSED;
        }
        match done_rx.recv() {
            Ok(status) => status,
            Err(_) => zx::sys::ZX_ERR_PEER_CLOSED,
        }
    }))
    .unwrap_or(zx::sys::ZX_ERR_INTERNAL)
}

/// Shuts down `server`, joins its background thread, and frees all associated resources.
///
/// # Safety
///
/// - `server` must be either null or a pointer returned by `sysmem_rust_server_create` that has
///   not previously been destroyed, with no concurrent calls to `sysmem_rust_server_*` in flight.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sysmem_rust_server_destroy(server: *mut SysmemRustServer) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if server.is_null() {
            return;
        }
        // SAFETY: Caller guarantees unique ownership of a live `Box::into_raw` pointer from
        // `sysmem_rust_server_create`.
        let mut boxed = unsafe { Box::from_raw(server) };
        let _ = boxed.tx.unbounded_send(Command::Shutdown);
        if let Some(thread) = boxed.thread.take() {
            let _ = thread.join();
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy;

    #[fuchsia::test]
    async fn create_connect_and_destroy_ffi_lifecycle_and_errors() {
        // Null `out_server` returns `ZX_ERR_INVALID_ARGS`.
        assert_eq!(
            unsafe { sysmem_rust_server_create(std::ptr::null_mut()) },
            zx::sys::ZX_ERR_INVALID_ARGS
        );

        // Destroying a null server is a no-op.
        unsafe { sysmem_rust_server_destroy(std::ptr::null_mut()) };

        // Null server still consumes (closes) a valid handle and returns `ZX_ERR_INVALID_ARGS`.
        let (peer_chan, server_chan) = zx::Channel::create();
        let status = unsafe {
            sysmem_rust_server_connect_allocator2(
                std::ptr::null_mut(),
                zx::NullableHandle::from(server_chan).into_raw(),
            )
        };
        assert_eq!(status, zx::sys::ZX_ERR_INVALID_ARGS);
        assert!(
            peer_chan
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok()
        );

        // Live server creation succeeds.
        let mut server: *mut SysmemRustServer = std::ptr::null_mut();
        assert_eq!(unsafe { sysmem_rust_server_create(&mut server) }, zx::sys::ZX_OK);
        assert!(!server.is_null());

        // `ZX_HANDLE_INVALID` returns `ZX_ERR_BAD_HANDLE`.
        assert_eq!(
            unsafe { sysmem_rust_server_connect_allocator2(server, zx::sys::ZX_HANDLE_INVALID) },
            zx::sys::ZX_ERR_BAD_HANDLE
        );

        // Non-channel handle returns `ZX_ERR_WRONG_TYPE` and closes the handle.
        let (ep1, ep2) = zx::EventPair::create();
        assert_eq!(
            unsafe {
                sysmem_rust_server_connect_allocator2(
                    server,
                    zx::NullableHandle::from(ep2).into_raw(),
                )
            },
            zx::sys::ZX_ERR_WRONG_TYPE
        );
        assert!(
            ep1.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok()
        );

        // Live `fuchsia.sysmem2.Allocator` round trip succeeds.
        let (alloc_proxy, alloc_server_end) = create_proxy::<fsysmem2::AllocatorMarker>();
        assert_eq!(
            unsafe {
                sysmem_rust_server_connect_allocator2(
                    server,
                    zx::NullableHandle::from(alloc_server_end.into_channel()).into_raw(),
                )
            },
            zx::sys::ZX_OK
        );
        let (tok_proxy, tok_server_end) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
        alloc_proxy
            .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(tok_server_end),
                ..Default::default()
            })
            .unwrap();
        tok_proxy.sync().await.unwrap();

        // Destroy the server before dropping the unallocated token proxy so the server thread
        // shuts down cleanly without logging a `PEER_CLOSED` or "Zero clients remain" error.
        unsafe { sysmem_rust_server_destroy(server) };
        drop(tok_proxy);
        drop(alloc_proxy);
    }
}
