// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/sysmem-server-rust/ffi.h>
#include <lib/zx/channel.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <gtest/gtest.h>

namespace {

TEST(SysmemServerRustFfiCppTest, CreateConnectAndDestroy) {
  EXPECT_EQ(sysmem_rust_server_create(nullptr), ZX_ERR_INVALID_ARGS);
  sysmem_rust_server_destroy(nullptr);

  sysmem_rust_server* server = nullptr;
  ASSERT_EQ(sysmem_rust_server_create(&server), ZX_OK);
  ASSERT_NE(server, nullptr);

  EXPECT_EQ(sysmem_rust_server_connect_allocator2(server, ZX_HANDLE_INVALID), ZX_ERR_BAD_HANDLE);

  zx::channel client_end;
  zx::channel server_end;
  ASSERT_EQ(zx::channel::create(0, &client_end, &server_end), ZX_OK);
  EXPECT_EQ(sysmem_rust_server_connect_allocator2(server, server_end.release()), ZX_OK);

  client_end.reset();
  sysmem_rust_server_destroy(server);
}

}  // namespace
