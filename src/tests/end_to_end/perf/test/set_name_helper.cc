// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <string.h>
#include <zircon/process.h>
#include <zircon/syscalls.h>
#include <zircon/threads.h>

#include <gtest/gtest.h>

TEST(SetNameHelper, RenameWithNulPaddedBuffer) {
  char proc_name_buf[ZX_MAX_NAME_LEN] = {};
  constexpr const char kProcName[] = "nul_padded_proc";
  memcpy(proc_name_buf, kProcName, sizeof(kProcName) - 1);
  // Pass the full 32-byte buffer containing trailing NULs.
  ASSERT_EQ(
      zx_object_set_property(zx_process_self(), ZX_PROP_NAME, proc_name_buf, sizeof(proc_name_buf)),
      ZX_OK);

  char thread_name_buf[ZX_MAX_NAME_LEN] = {};
  constexpr const char kThreadName[] = "nul_padded_thread";
  memcpy(thread_name_buf, kThreadName, sizeof(kThreadName) - 1);
  // Pass the full 32-byte buffer containing trailing NULs.
  ASSERT_EQ(zx_object_set_property(zx_thread_self(), ZX_PROP_NAME, thread_name_buf,
                                   sizeof(thread_name_buf)),
            ZX_OK);
}
