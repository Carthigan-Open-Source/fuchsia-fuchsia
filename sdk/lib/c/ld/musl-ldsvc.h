// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_LD_MUSL_LDSVC_H_
#define LIB_C_LD_MUSL_LDSVC_H_

#include <stdalign.h>
#include <stdbool.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

__BEGIN_CDECLS

struct dso;  // Private in dynlink.c.

// Opaque in-place storage for ld::LoaderServiceClient<ModuleProxy>.
// Lifetime is bounded by _dl_ldsvc_client_init() and _dl_ldsvc_client_destroy().
typedef struct {
  alignas(8) unsigned char bytes[17 * sizeof(void*)];
} dl_ldsvc_client_t;

// These are defined in C++ (musl-ldsvc.cc) and called from dynlink.c (and
// other legacy libc ldsvc helpers).  musl-ldsvc.cc wholly owns the stored
// loader service channel handle and its pending startup Config() string.
//
// Installs the startup loader service channel handle and optional startup
// Config() string (which may be NULL), returning any previously stored handle.
// Called once during single-threaded early startup.
zx_handle_t _dl_ldsvc_init(zx_handle_t channel, const char* config) __LOCAL;

// Returns the currently stored loader service channel handle (or
// ZX_HANDLE_INVALID if none is installed or a client session currently owns
// it) without transferring ownership.  Caller must hold _dlfcn_lock() or
// _dl_wrlock().
zx_handle_t _dl_ldsvc_get(void) __LOCAL;

// Replaces the stored loader service channel handle with `new_svc`, clears any
// pending startup Config() string so post-startup custom loader services are
// never sent Config(), and returns ownership of the previous handle.  Caller
// must hold _dl_wrlock().
zx_handle_t _dl_ldsvc_set(zx_handle_t new_svc) __LOCAL;

// _dl_ldsvc_client_init() constructs the client in-place in `storage`, taking
// ownership of the stored loader service channel handle until
// _dl_ldsvc_client_destroy() restores it.  Every initialized client must be
// torn down with _dl_ldsvc_client_destroy() unless the process is about to
// exit.
void _dl_ldsvc_client_init(dl_ldsvc_client_t* storage) __NONNULL((1)) __LOCAL;

// Drains and discards any in-flight prefetch and Config() replies on `storage`
// so _dl_ldsvc_client_destroy() can safely reclaim the channel after an early
// failure.  Leaves the client alive and still owning the channel.
void _dl_ldsvc_client_abort(dl_ldsvc_client_t* storage) __NONNULL((1)) __LOCAL;

// Destroys the client in `storage` and returns ownership of its channel handle
// (or ZX_HANDLE_INVALID if none was installed or the channel failed) back to
// musl-ldsvc storage.  All prefetched requests must already have been fetched
// or drained via abort.
void _dl_ldsvc_client_destroy(dl_ldsvc_client_t* storage) __NONNULL((1)) __LOCAL;

// Queues an asynchronous LoadObject(`name`) request associated with `module`,
// which must remain valid until fetched or aborted.  If a startup Config()
// string is still pending, sends Config() once before this request.  `more`
// hints whether additional prefetches will follow in the same batch.
bool _dl_ldsvc_client_prefetch(dl_ldsvc_client_t* storage, const char* name, struct dso* module,
                               bool more) __NONNULL((1, 2, 3)) __LOCAL;

// Completes the fetch for `module` and returns ownership of the resulting VMO
// handle, or ZX_HANDLE_INVALID on failure (already reported via _dl_ldsvc_error).
zx_handle_t _dl_ldsvc_client_fetch(dl_ldsvc_client_t* storage, const char* name, struct dso* module)
    __NONNULL((1, 2, 3)) __LOCAL;

// These are defined in dynlink.c and called by musl-ldsvc.cc.
// Only function symbols cross the dynlink.c <-> basic-ABI boundary so that
// HWASan global tagging in dynlink.c never collides with uninstrumented
// PC-relative relocations in musl-ldsvc.basic.
void _dl_ldsvc_error(const char* format, ...) __PRINTFLIKE(1, 2) __LOCAL;
const char* _dl_ldsvc_dso_name(const struct dso*) __NONNULL((1)) __LOCAL;
const char* _dl_ldsvc_dso_needed_by(const struct dso*) __NONNULL((1)) __LOCAL;
zx_handle_t* _dl_ldsvc_dso_vmo(struct dso*) __NONNULL((1)) __LOCAL;

__END_CDECLS

#endif  // LIB_C_LD_MUSL_LDSVC_H_
