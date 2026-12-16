// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zx/channel.h>
#include <zircon/types.h>

#include <cstdint>
#include <string_view>

constexpr std::string_view kPayload = "ldsvc-client";

extern "C" int64_t TestStart(                   //
    zx_handle_t bootstrap_channel, void* vdso,  //
    zx_handle_t svc_server_end, zx_handle_t ldsvc_client_end) {
  // The bootstrap handle is a channel where the test that launched this
  // process will wait for a message.
  zx::channel bootstrap{bootstrap_channel};
  zx::channel svc{svc_server_end};
  zx::channel ldsvc{ldsvc_client_end};

  // Write back on the bootstrap channel to transfer the ldsvc client end back
  // to the test for validation.  After exit the test will inspect the message
  // from the bootstrap channel.
  zx_handle_t ldsvc_handle = ldsvc.release();
  return bootstrap.write(0, kPayload.data(), kPayload.size(), &ldsvc_handle, 1);
}
