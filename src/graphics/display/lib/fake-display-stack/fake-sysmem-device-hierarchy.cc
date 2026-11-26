// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/lib/fake-display-stack/fake-sysmem-device-hierarchy.h"

#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/sysmem-server-rust/ffi.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <memory>
#include <utility>

namespace fake_display {

zx::result<std::unique_ptr<FakeSysmemDeviceHierarchy>> FakeSysmemDeviceHierarchy::Create() {
  sysmem_rust_server* server = nullptr;
  const zx_status_t status = sysmem_rust_server_create(&server);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(std::unique_ptr<FakeSysmemDeviceHierarchy>(new FakeSysmemDeviceHierarchy(server)));
}

FakeSysmemDeviceHierarchy::FakeSysmemDeviceHierarchy(sysmem_rust_server* sysmem_server)
    : sysmem_server_(sysmem_server) {
  ZX_DEBUG_ASSERT(sysmem_server_ != nullptr);
}

zx::result<fidl::ClientEnd<fuchsia_sysmem2::Allocator>>
FakeSysmemDeviceHierarchy::ConnectAllocator2() {
  auto [sysmem_client, sysmem_server] = fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
  const zx_status_t status =
      sysmem_rust_server_connect_allocator2(sysmem_server_, sysmem_server.TakeChannel().release());
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(std::move(sysmem_client));
}

FakeSysmemDeviceHierarchy::~FakeSysmemDeviceHierarchy() {
  sysmem_rust_server_destroy(sysmem_server_);
  sysmem_server_ = nullptr;
}

}  // namespace fake_display
