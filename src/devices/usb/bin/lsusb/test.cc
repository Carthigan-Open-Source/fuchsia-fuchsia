// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fdio/spawn.h>
#include <lib/zx/process.h>
#include <zircon/syscalls/object.h>

#include <zxtest/zxtest.h>

namespace {

void RunLsusb(const char* const argv[]) {
  zx::process process;
  ASSERT_OK(fdio_spawn(ZX_HANDLE_INVALID, FDIO_SPAWN_CLONE_ALL, "/pkg/bin/lsusb", argv,
                       process.reset_and_get_address()));
  ASSERT_OK(process.wait_one(ZX_PROCESS_TERMINATED, zx::time::infinite(), nullptr));
  zx_info_process_t info;
  ASSERT_OK(process.get_info(ZX_INFO_PROCESS, &info, sizeof(info), nullptr, nullptr));
  ASSERT_TRUE(info.flags & ZX_INFO_PROCESS_FLAG_EXITED);
  ASSERT_EQ(info.return_code, 0);
}

}  // namespace

TEST(lsusb, ListDevices) {
  const char* const kArgs[] = {"/pkg/bin/lsusb", nullptr};
  ASSERT_NO_FATAL_FAILURE(RunLsusb(kArgs));
}

TEST(lsusb, ListTree) {
  const char* const kArgs[] = {"/pkg/bin/lsusb", "-t", nullptr};
  ASSERT_NO_FATAL_FAILURE(RunLsusb(kArgs));
}
