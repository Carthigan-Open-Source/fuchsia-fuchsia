// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/ld/fuchsia-ldsvc.h>
#include <lib/zx/channel.h>
#include <zircon/compiler.h>
#include <zircon/dlfcn.h>
#include <zircon/errors.h>

#include <utility>

#include "musl-ldsvc.h"

extern "C" {
void _dlfcn_lock(void) __LOCAL;
void _dlfcn_unlock(void) __LOCAL;
}

__EXPORT zx_status_t dl_clone_loader_service(zx_handle_t* out) {
  _dlfcn_lock();
  auto unlock = fit::defer([] { _dlfcn_unlock(); });
  zx::unowned_channel svc{_dl_ldsvc_get()};
  if (!svc->is_valid()) {
    return ZX_ERR_UNAVAILABLE;
  }
  auto result = ld::LoaderServiceClone(svc->borrow());
  if (result.is_error()) {
    return result.status_value();
  }
  auto cloned = *std::move(result);
  if (cloned.is_error()) {
    return cloned.status_value();
  }
  *out = cloned->release();
  return ZX_OK;
}
