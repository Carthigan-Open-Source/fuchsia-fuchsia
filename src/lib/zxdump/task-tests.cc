// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zxdump/task.h>
#include <zircon/syscalls.h>

#include <limits>

#include <gtest/gtest.h>

#include "dump-tests.h"
#include "rights.h"

namespace {

TEST(ZxdumpTests, TaskBasic) {
  zxdump::testing::TestProcess process;
  constexpr const char* kChildName = "task-basic-test";

  ASSERT_NO_FATAL_FAILURE(process.SpawnAction({
      .action = FDIO_SPAWN_ACTION_SET_NAME,
      .name = {kChildName},
  }));
  ASSERT_NO_FATAL_FAILURE(process.StartChild());

  zxdump::TaskHolder holder;
  auto insert_result = holder.Insert(process.handle());
  ASSERT_TRUE(insert_result.is_ok()) << insert_result.error_value();

  // The dump has no jobs, so there should be a placeholder "super-root".
  EXPECT_EQ(ZX_KOID_INVALID, holder.root_job().koid());

  auto processes = holder.root_job().processes();
  ASSERT_TRUE(processes.is_ok()) << processes.error_value();

  // The fake job should have exactly one process.
  EXPECT_EQ(processes->get().size(), 1u);
  for (auto& [read_koid, read_process] : processes->get()) {
    EXPECT_NE(read_koid, ZX_KOID_INVALID);

    // Get the basic info from the real live process handle.
    zx_info_handle_basic_t basic;
    ASSERT_EQ(ZX_OK, process.borrow()->get_info(ZX_INFO_HANDLE_BASIC, &basic, sizeof(basic),
                                                nullptr, nullptr));
    EXPECT_EQ(read_koid, basic.koid);
    EXPECT_EQ(ZX_OBJ_TYPE_PROCESS, basic.type);

    auto read_basic = read_process.get_info<ZX_INFO_HANDLE_BASIC>();
    ASSERT_TRUE(read_basic.is_ok()) << read_basic.error_value();
    EXPECT_EQ(basic.koid, read_basic->koid);
    EXPECT_EQ(basic.rights, read_basic->rights);
    EXPECT_EQ(basic.type, read_basic->type);
    EXPECT_EQ(basic.related_koid, read_basic->related_koid);

    auto read_name = read_process.get_property<ZX_PROP_NAME>();
    ASSERT_TRUE(read_name.is_ok()) << read_name.error_value();
    EXPECT_STREQ(kChildName, read_name->data());

    auto threads = read_process.threads();
    ASSERT_TRUE(threads.is_ok()) << threads.error_value();

    // The test process has only one thread.
    EXPECT_EQ(threads->get().size(), 1u);
    for (auto& [thread_koid, thread] : threads->get()) {
      zx::handle child_handle;
      ASSERT_EQ(ZX_OK,
                process.borrow()->get_child(thread_koid, zxdump::kThreadRights, &child_handle));
      ASSERT_EQ(ZX_OK, child_handle.get_info(ZX_INFO_HANDLE_BASIC, &basic, sizeof(basic), nullptr,
                                             nullptr));
      read_basic = thread.get_info<ZX_INFO_HANDLE_BASIC>();
      ASSERT_TRUE(read_basic.is_ok()) << read_basic.error_value();
      EXPECT_EQ(basic.koid, read_basic->koid);
      EXPECT_EQ(basic.type, read_basic->type);
      EXPECT_EQ(basic.related_koid, read_basic->related_koid);
    }
  }
}

TEST(ZxdumpTests, ReadMemoryFromLiveProcess) {
  zxdump::testing::TestProcessForMemory process;
  ASSERT_NO_FATAL_FAILURE(process.StartChild());

  zxdump::TaskHolder holder;
  auto insert_result = holder.Insert(process.handle());
  ASSERT_TRUE(insert_result.is_ok()) << insert_result.error_value();

  ASSERT_NO_FATAL_FAILURE(process.CheckDump(holder));
}

TEST(ZxdumpTests, ReadMemoryFromLiveProcessCacheEviction) {
  zxdump::testing::TestProcessForMemory process;
  ASSERT_NO_FATAL_FAILURE(process.StartChild());

  zxdump::TaskHolder holder;
  auto insert_result = holder.Insert(process.handle());
  ASSERT_TRUE(insert_result.is_ok()) << insert_result.error_value();

  auto find_result = holder.root_job().find(process.koid());
  ASSERT_TRUE(find_result.is_ok()) << find_result.error_value();
  ASSERT_EQ(find_result->get().type(), ZX_OBJ_TYPE_PROCESS);
  auto& live_process = static_cast<zxdump::Process&>(find_result->get());

  const size_t page_size = zx_system_get_page_size();
  const uint64_t base = process.pages_ptr();

  // Repeatedly reading and releasing the same cached page must not leak
  // cache_size_ or hit eviction assertions when the limit is 1 page.
  holder.set_memory_cache_limit(page_size);
  EXPECT_EQ(holder.memory_cache_limit(), page_size);
  for (int i = 0; i < 16; ++i) {
    auto page = live_process.read_memory<std::byte>(base, 16);
    ASSERT_TRUE(page.is_ok()) << page.error_value();
    EXPECT_EQ(page->size(), 16u);
  }

  // Populate 3 distinct cached pages, hold one Buffer alive, and shrink the
  // cache limit to 0 so multiple unreferenced pages must be evicted in one
  // PruneCache() pass without disturbing the live Buffer.
  holder.set_memory_cache_limit(4 * page_size);
  {
    auto p0 = live_process.read_memory<std::byte>(base, 16);
    ASSERT_TRUE(p0.is_ok()) << p0.error_value();
    auto p1 = live_process.read_memory<std::byte>(base + page_size, 16);
    ASSERT_TRUE(p1.is_ok()) << p1.error_value();
    auto p2 = live_process.read_memory<std::byte>(process.text_ptr(), 1);
    ASSERT_TRUE(p2.is_ok()) << p2.error_value();

    // Release p0 and p2 into the cache while keeping p1 referenced.
    p0 = fit::ok(zxdump::Buffer<std::byte>{});
    p2 = fit::ok(zxdump::Buffer<std::byte>{});

    holder.set_memory_cache_limit(0);
    EXPECT_EQ(p1->size(), 16u);
  }

  // After dropping p1 and with limit == 0, further reads still succeed cleanly.
  auto again = live_process.read_memory<std::byte>(base, 2 * page_size);
  ASSERT_TRUE(again.is_ok()) << again.error_value();
  EXPECT_EQ(again->size(), 2 * page_size);

  // Zero-size and address-wraparound reads must not underflow or overflow.
  auto empty = live_process.read_memory<std::byte>(base, 0);
  ASSERT_TRUE(empty.is_ok()) << empty.error_value();
  EXPECT_TRUE(empty->empty());

  auto wrap = live_process.read_memory<std::byte>(std::numeric_limits<uint64_t>::max() - 4, 16);
  ASSERT_TRUE(wrap.is_error());
  EXPECT_EQ(wrap.error_value().status_, ZX_ERR_NO_MEMORY);

  // kLess reads clamp to the first page rather than failing on an oversized
  // upper bound.
  auto less_max = live_process.read_memory<std::byte>(base, std::numeric_limits<size_t>::max(),
                                                      zxdump::ReadMemorySize::kLess);
  ASSERT_TRUE(less_max.is_ok()) << less_max.error_value();
  EXPECT_GT(less_max->size(), 0u);
  EXPECT_LE(less_max->size(), page_size);
}

TEST(ZxdumpTests, TaskProcessThreads) {
  zxdump::testing::TestProcessForThreads process;
  ASSERT_NO_FATAL_FAILURE(process.StartChild());

  zxdump::TaskHolder holder;
  auto insert_result = holder.Insert(process.handle());
  ASSERT_TRUE(insert_result.is_ok()) << insert_result.error_value();

  ASSERT_NO_FATAL_FAILURE(process.CheckDump(holder));
}

}  // namespace
