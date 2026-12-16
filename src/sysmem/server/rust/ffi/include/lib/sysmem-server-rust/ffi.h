// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_SYSMEM_SERVER_RUST_FFI_INCLUDE_LIB_SYSMEM_SERVER_RUST_FFI_H_
#define SRC_SYSMEM_SERVER_RUST_FFI_INCLUDE_LIB_SYSMEM_SERVER_RUST_FFI_H_

#include <zircon/compiler.h>
#include <zircon/types.h>

#ifdef __cplusplus
extern "C" {
#endif

// Opaque handle to a self-contained in-process Rust sysmem server running on a
// dedicated background thread with a `fuchsia_async::LocalExecutor`.
struct sysmem_rust_server;

// Starts an unprivileged test-mode in-process Rust sysmem server
// (`CreateArgs::default()`: no BTI, pooled/protected heaps, structured config,
// Inspect, Cobalt, or scheduler profile setup) on a background thread and
// blocks until initialization finishes.
//
// NULL handling:
// - If `out_server == NULL`, returns `ZX_ERR_INVALID_ARGS`.
// - Otherwise, `*out_server` is initialized to `NULL` before work begins and set to
//   a valid server handle on `ZX_OK` (remaining `NULL` on error).
//
// Errors:
// - `ZX_ERR_INVALID_ARGS`: `out_server == NULL`.
// - `ZX_ERR_NO_RESOURCES`: failed to spawn the background server thread.
// - `ZX_ERR_INTERNAL`: server initialization failed or panicked on the server thread.
// - Other `zx_status_t` errors propagated from `SysmemServer::create`.
//
// Ownership and thread-safety:
// - Safe to call concurrently from any thread to create independent server instances.
// - On `ZX_OK`, caller owns `*out_server` and must eventually pass it to
//   `sysmem_rust_server_destroy`.
__WARN_UNUSED_RESULT zx_status_t sysmem_rust_server_create(struct sysmem_rust_server** out_server);

// Binds the server end of a `fuchsia.sysmem2.Allocator` channel to `server`,
// blocking until the server thread has registered the allocator binding.
//
// NULL handling:
// - If `server == NULL`, closes `allocator_server_end` (if valid) and returns
//   `ZX_ERR_INVALID_ARGS`.
//
// Handle type and ownership:
// - `allocator_server_end` must be a valid `ZX_OBJ_TYPE_CHANNEL` handle or
//   `ZX_HANDLE_INVALID` (which returns `ZX_ERR_BAD_HANDLE`). Passing a valid
//   non-channel handle closes it and returns `ZX_ERR_WRONG_TYPE`.
// - Ownership of `allocator_server_end` is always consumed, including on error.
//
// Errors:
// - `ZX_ERR_INVALID_ARGS`: `server == NULL`.
// - `ZX_ERR_BAD_HANDLE`: `allocator_server_end == ZX_HANDLE_INVALID`.
// - `ZX_ERR_WRONG_TYPE`: `allocator_server_end` is a valid non-channel handle.
// - `ZX_ERR_PEER_CLOSED`: the background server thread has exited or shut down.
// - `ZX_ERR_INTERNAL`: internal error or panic while dispatching the request.
//
// Thread-safety:
// - Safe to call concurrently from multiple threads while `server` is live and
//   not concurrently being destroyed by `sysmem_rust_server_destroy`.
__WARN_UNUSED_RESULT zx_status_t sysmem_rust_server_connect_allocator2(
    struct sysmem_rust_server* server, zx_handle_t allocator_server_end);

// Shuts down `server`, joins its background thread, and frees all resources.
//
// NULL handling:
// - Passing `NULL` is a no-op.
//
// Ownership and thread-safety:
// - Consumes `server`. Requires exclusive ownership of `server` with no
//   concurrent `sysmem_rust_server_*` calls in flight on the same `server`.
void sysmem_rust_server_destroy(struct sysmem_rust_server* server);

#ifdef __cplusplus
}  // extern "C"
#endif

#endif  // SRC_SYSMEM_SERVER_RUST_FFI_INCLUDE_LIB_SYSMEM_SERVER_RUST_FFI_H_
