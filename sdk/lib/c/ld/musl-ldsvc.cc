// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "musl-ldsvc.h"

#include <lib/elfldltl/diagnostics.h>
#include <lib/ld/fuchsia-ldsvc.h>

#include <cassert>
#include <memory>
#include <new>
#include <string_view>
#include <utility>

namespace {

// Lightweight adapter satisfying ld::LoaderServiceClientModule for dynlink.c's
// opaque `struct dso*`.  Owning VMO handles returned by out-of-order replies
// are parked in `dso->prefetch_vmo` via _dl_ldsvc_dso_vmo() until consumed by
// take_prefetch_vmo() (or closed by unmap_library() on rollback).
struct ModuleProxy {
  std::string_view prefetch_name() const { return _dl_ldsvc_dso_name(module); }

  void set_prefetch_vmo(zx::vmo vmo) const {
    zx_handle_t& handle = *_dl_ldsvc_dso_vmo(module);
    assert(handle == ZX_HANDLE_INVALID);
    handle = vmo.release();
  }

  zx::vmo take_prefetch_vmo() const {
    zx_handle_t& handle = *_dl_ldsvc_dso_vmo(module);
    return zx::vmo{std::exchange(handle, ZX_HANDLE_INVALID)};
  }

  bool PrefetchFailure(auto& diag, zx_status_t status) const {
    if (const char* needed_by = _dl_ldsvc_dso_needed_by(module)) {
      return diag.SystemError("Error loading shared library ", prefetch_name(), ": ",
                              elfldltl::ZirconError{status}, " (needed by ", needed_by, ")");
    }
    return diag.SystemError("Error loading shared library ", prefetch_name(), ": ",
                            elfldltl::ZirconError{status});
  }

  dso* module;
};

using Client = ld::LoaderServiceClient<ModuleProxy>;
static_assert(alignof(dl_ldsvc_client_t) >= alignof(Client));
static_assert(sizeof(dl_ldsvc_client_t) == sizeof(Client));

Client& GetClient(dl_ldsvc_client_t* storage) {
  return *std::launder(reinterpret_cast<Client*>(storage->bytes));
}

struct Flags {
  [[no_unique_address]] elfldltl::FixedBool<true, 0> multiple_errors;
  [[no_unique_address]] elfldltl::FixedBool<false, 1> warnings_are_errors;
  [[no_unique_address]] elfldltl::FixedBool<false, 2> extra_checking;
};

constexpr auto MakeDiagnostics() {
  return elfldltl::Diagnostics{elfldltl::PrintfDiagnosticsReport(_dl_ldsvc_error), Flags{}};
}

// Stored loader service channel handle and pending startup Config() string.
// Plain POD types keep musl-ldsvc.basic free of static constructors and
// __cxa_atexit destructors.
zx_handle_t gLoaderSvc = ZX_HANDLE_INVALID;
const char* gLoaderSvcConfig = nullptr;

}  // namespace

zx_handle_t _dl_ldsvc_init(zx_handle_t channel, const char* config) {
  gLoaderSvcConfig = config;
  return std::exchange(gLoaderSvc, channel);
}

zx_handle_t _dl_ldsvc_get(void) { return gLoaderSvc; }

zx_handle_t _dl_ldsvc_set(zx_handle_t new_svc) {
  gLoaderSvcConfig = nullptr;
  return std::exchange(gLoaderSvc, new_svc);
}

// Begins the in-place lifetime of Client in `storage`, taking ownership of
// `gLoaderSvc` until _dl_ldsvc_client_destroy() restores it.
void _dl_ldsvc_client_init(dl_ldsvc_client_t* storage) {
  new (storage->bytes) Client{zx::channel{std::exchange(gLoaderSvc, ZX_HANDLE_INVALID)}};
}

// Drains any pending replies without ending the Client lifetime or releasing
// its channel handle.
void _dl_ldsvc_client_abort(dl_ldsvc_client_t* storage) {
  auto diag = MakeDiagnostics();
  GetClient(storage).Abort(diag);
}

// Reclaims the owned channel handle from Finish() back into `gLoaderSvc` and
// ends the in-place Client lifetime.
void _dl_ldsvc_client_destroy(dl_ldsvc_client_t* storage) {
  Client& client = GetClient(storage);
  assert(gLoaderSvc == ZX_HANDLE_INVALID);
  gLoaderSvc = std::move(client).Finish().release();
  std::destroy_at(&client);
}

// Issues a non-blocking prefetch on the active Client.  `module` is borrowed
// by pointer and must stay alive until fetched or aborted.  Defers Config()
// until the first dependency request on the startup loader service.
bool _dl_ldsvc_client_prefetch(dl_ldsvc_client_t* storage, const char* name, struct dso* module,
                               bool more) {
  Client& client = GetClient(storage);
  auto diag = MakeDiagnostics();
  const elfldltl::Soname<> soname{name};
  const ModuleProxy proxy{module};
  if (const char* config = std::exchange(gLoaderSvcConfig, nullptr)) {
    return client.prefetch_function(config)(diag, soname, proxy, more);
  }
  return client.prefetch_function()(diag, soname, proxy, more);
}

// Completes a pending fetch and transfers ownership of the returned VMO handle
// to the caller (or returns ZX_HANDLE_INVALID on error).
zx_handle_t _dl_ldsvc_client_fetch(dl_ldsvc_client_t* storage, const char* name,
                                   struct dso* module) {
  auto diag = MakeDiagnostics();
  auto result =
      GetClient(storage).fetch_function()(diag, elfldltl::Soname<>{name}, ModuleProxy{module});
  if (result.is_error()) [[unlikely]] {
    return ZX_HANDLE_INVALID;
  }
  return result->release().release();
}
