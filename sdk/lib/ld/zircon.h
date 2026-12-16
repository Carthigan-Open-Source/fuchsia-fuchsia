// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_LD_ZIRCON_H_
#define LIB_LD_ZIRCON_H_

#include <fidl/fuchsia.ldsvc/cpp/markers.h>
#include <lib/elfldltl/fidl.h>
#include <lib/elfldltl/vmar-loader.h>
#include <lib/elfldltl/zircon.h>
#include <lib/ld/fuchsia-ldsvc.h>
#include <lib/ld/log-zircon.h>
#include <lib/zx/channel.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>

#include <cassert>
#include <string>
#include <utility>

#include "startup-load.h"

namespace ld {

// This adds the methods for the ld::LoaderServiceClientModule concept.
class StartupModule : public StartupModuleBase<StartupModule, elfldltl::LocalVmarLoader> {
 public:
  using StartupModuleBase::StartupModuleBase;

  std::string_view prefetch_name() { return name().str(); }

  void set_prefetch_vmo(zx::vmo vmo) {
    assert(!prefetch_vmo_);
    prefetch_vmo_ = std::move(vmo);
  }

  zx::vmo take_prefetch_vmo() { return std::move(prefetch_vmo_); }

  // This only gets ld::Diagnostics& in fact, but the concept checks against an
  // arbitrary Diagnostics object, so we work with one here.
  bool PrefetchFailure(auto& diag, zx_status_t status) {
    if (status == ZX_ERR_NOT_FOUND) {
      return diag.MissingDependency(name().str());
    }
    return diag.SystemError(  //
        [] { return elfldltl::FidlMethodName<fuchsia_ldsvc::Loader>("LoadObject") + "(\""; },
        name().str(), "\"): ", elfldltl::ZirconError{status});
  }

 private:
  zx::vmo prefetch_vmo_;
};

using StartupLoaderService = LoaderServiceClient<StartupModule&>;

// This collects the data from the bootstrap channel.
struct StartupData {
  DiagnosticsBuffer<> diagnostics_buffer;
  Log log;

  zx::vmar vmar;       // VMAR for allocation and module-loading.
  zx::vmar self_vmar;  // VMAR for the dynamic linker load image.

  zx::vmo executable_vmo;

  zx::channel ldsvc;

  bool ld_debug = false;
};

StartupData ReadBootstrap(zx::unowned_channel bootstrap);

}  // namespace ld

#endif  // LIB_LD_ZIRCON_H_
